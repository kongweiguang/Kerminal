//! The window orientation is coordinated with external commands, shortcut keys, and tag events. Plugin-related RPC calls are still executed by the application services.
//!
//! @author kongweiguang

use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{Context, DummyKeyboardMapper, KeyBinding, KeyBindingContextPredicate};
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    external_contributions::PreparedPlugin,
    workspace::{WorkspaceSessionTab, WorkspaceTargetRef},
};
use kerminal_domain::plugins::PluginId;
use serde_json::{Map, Value, json};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::RootView;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING_EVENTS: usize = 128;

// This pure-state module does not rely on windows or I/O operations, making it convenient to verify identities and manage lifecycle processes without launching the desktop interface.
mod command_logic {
    use std::{
        collections::{BTreeMap, VecDeque},
        time::Instant,
    };

    /// The complete identity is frozen by the host; commands with the same name from different plugins cannot overlap each other.
    #[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
    pub(crate) struct PluginCommandId {
        pub(crate) plugin: String,
        pub(crate) command: String,
    }

    /// The command entry only contains the stable identity, without any information about the original host configuration or credentials being sent to the plugin.
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(crate) struct PluginCommandContext {
        pub(crate) tab: Option<String>,
        pub(crate) host: Option<String>,
    }

    /// When the panel is opened, the target is fixed together with the panel itself. During confirmation, no need to reset the focus to find an alternative target.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct PluginCommandInvocation {
        pub(crate) id: PluginCommandId,
        pub(crate) context: PluginCommandContext,
    }

    /// The list displays the same freeze statement as the shortcut keys. Changes in the title do not affect the identity determination.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct PluginCommand {
        pub(crate) id: PluginCommandId,
        pub(crate) title: String,
        pub(crate) keybinding: Option<String>,
    }

    /// Only the complete translation markers are expanded, and the empty translations are set to fallback. When these markers are missing, the placeholder markers cannot be used as command titles.
    pub(super) fn localized_title(
        translations: &BTreeMap<String, BTreeMap<String, String>>,
        locale: &str,
        title: &str,
    ) -> Option<String> {
        let value = match title
            .strip_prefix('%')
            .and_then(|value| value.strip_suffix('%'))
        {
            Some(key) if !key.is_empty() => translations
                .get(locale)
                .and_then(|messages| messages.get(key))
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    translations
                        .get("en")
                        .and_then(|messages| messages.get(key))
                })
                .map(String::as_str),
            _ => Some(title),
        };
        value
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    }

    /// When global plugin shortcut keys overlap with existing combination key prefixes, they must be reserved to prevent accidental overwriting of user settings.
    pub(super) fn sequences_overlap(left: &str, right: &str) -> bool {
        left == right
            || left
                .strip_prefix(right)
                .is_some_and(|rest| rest.starts_with(' '))
            || right
                .strip_prefix(left)
                .is_some_and(|rest| rest.starts_with(' '))
    }

    /// The same command can only retain one request at a time; each generation prevents the canceled late receipts from continuing new requests.
    pub(super) struct InFlight<T> {
        next: u64,
        entries: BTreeMap<PluginCommandId, (u64, T)>,
    }

    impl<T> Default for InFlight<T> {
        /// The initial sequence numbers are not reused for completed requests, thereby avoiding confusion between two requests during the window’s lifetime.
        fn default() -> Self {
            Self {
                next: 0,
                entries: BTreeMap::new(),
            }
        }
    }

    impl<T> InFlight<T> {
        /// Rejection of duplicates and exhaustion of serial numbers; the resources held by the caller will be automatically released upon rejection.
        pub(super) fn begin(&mut self, id: PluginCommandId, resource: T) -> Option<u64> {
            if self.entries.contains_key(&id) {
                return None;
            }
            let next = self.next.checked_add(1)?;
            self.next = next;
            self.entries.insert(id, (next, resource));
            Some(next)
        }

        /// Only those requests whose original identities and serial numbers match will be removed. Old results will not overwrite new ones.
        pub(super) fn finish(&mut self, id: &PluginCommandId, sequence: u64) -> bool {
            if self
                .entries
                .get(id)
                .is_some_and(|(current, _)| *current == sequence)
            {
                self.entries.remove(id);
                true
            } else {
                false
            }
        }

        /// Cancel all owner resources, but do not reset the serial numbers, to isolate old requests that are still in the cleanup phase.
        pub(super) fn clear(&mut self) {
            self.entries.clear();
        }
    }

    /// The results of joining the team are distinguished based on whether it’s a case of duplicate switching or capacity exhaustion. The latter case must be reported back to the window.
    #[derive(Debug, Eq, PartialEq)]
    pub(super) enum EnqueueResult {
        Queued,
        Unchanged,
        Full,
    }

    /// The tag changes are sent in order within the window; after canceling, the sequence numbers are retained to isolate late events.
    pub(super) struct TabEventQueue<T> {
        queued: VecDeque<(Option<String>, Instant)>,
        active: Option<(u64, T)>,
        next: u64,
        last_tab: Option<Option<String>>,
    }

    impl<T> Default for TabEventQueue<T> {
        /// Each window starts from a separate queue, ensuring that the selection status of other windows does not affect the deduplication process.
        fn default() -> Self {
            Self {
                queued: VecDeque::new(),
                active: None,
                next: 0,
                last_tab: None,
            }
        }
    }

    impl<T> TabEventQueue<T> {
        /// The capacity check occurs before making any changes to the final target. If the queue is still full, you can try again with the same tag.
        pub(super) fn enqueue(
            &mut self,
            tab: Option<String>,
            deadline: Instant,
            limit: usize,
        ) -> EnqueueResult {
            if self.last_tab.as_ref() == Some(&tab) {
                return EnqueueResult::Unchanged;
            }
            if self.queued.len() >= limit {
                return EnqueueResult::Full;
            }
            self.last_tab = Some(tab.clone());
            self.queued.push_back((tab, deadline));
            EnqueueResult::Queued
        }

        /// Only when the previous notification has been completed can we proceed to the next one. When all serial numbers are used up, the system will retain the first item in the queue and explicitly report any failures that occur.
        pub(super) fn begin(
            &mut self,
            resource: T,
        ) -> Result<Option<(u64, Option<String>, Instant)>, ()> {
            if self.active.is_some() || self.queued.is_empty() {
                return Ok(None);
            }
            let next = self.next.checked_add(1).ok_or(())?;
            let Some((tab, deadline)) = self.queued.pop_front() else {
                return Ok(None);
            };
            self.next = next;
            self.active = Some((next, resource));
            Ok(Some((next, tab, deadline)))
        }

        /// The newly created activity notifications after canceling the old notifications cannot be revoked.
        pub(super) fn finish(&mut self, sequence: u64) -> bool {
            if self
                .active
                .as_ref()
                .is_some_and(|(current, _)| *current == sequence)
            {
                self.active = None;
                true
            } else {
                false
            }
        }

        /// Release the cancel resources for the current notification and discard unsent items; re-evaluate the tags during the next queue insertion.
        pub(super) fn clear(&mut self) {
            self.queued.clear();
            self.active = None;
            self.last_tab = None;
        }
    }
}
// END COMMAND LOGIC

pub(crate) use command_logic::{
    PluginCommand, PluginCommandContext, PluginCommandId, PluginCommandInvocation,
};

/// GPUI Actions only carry stable command identities; the context must be captured by the window at the time of actual execution.
#[derive(Clone, Debug, PartialEq, gpui_kit::Action)]
#[action(name = "kerminal.plugin.command", no_json, no_register)]
pub(crate) struct PluginCommandAction {
    pub(crate) id: PluginCommandId,
}

/// If the installation fails, it’s important to provide detailed instructions for troubleshooting purposes. This helps ensure that any ineffective or conflicting configurations aren’t mistakenly considered to be working properly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PluginShortcutIssue {
    pub(crate) id: PluginCommandId,
    pub(crate) binding: String,
    pub(crate) reason: &'static str,
}

/// The window holds cancel resources and a bounded event queue; releasing the window will coordinate the cancellation of unfinished calls.
#[derive(Default)]
pub(super) struct PluginCommandState {
    commands: command_logic::InFlight<DropGuard>,
    events: command_logic::TabEventQueue<DropGuard>,
}

impl PluginCommandState {
    /// Discarding the request token will propagate the cancel; generations are not reset to prevent late acknowledgment from hitting new calls.
    pub(super) fn cancel(&mut self) {
        self.commands.clear();
        self.events.clear();
    }
}

/// The directory only consumes resources that are prepared during startup. Entries are sorted based on their full names, and titles are parsed according to the current language setting.
pub(crate) fn plugin_commands(plugins: &[Arc<PreparedPlugin>], locale: &str) -> Vec<PluginCommand> {
    let mut commands = Vec::new();
    for prepared in plugins {
        let manifest = &prepared.package.manifest;
        if manifest.id != prepared.id.as_str() || manifest.version != prepared.version.to_string() {
            tracing::warn!(plugin = %prepared.id, "插件命令快照身份不一致");
            continue;
        }
        for declaration in &manifest.contributes.commands {
            let Some(title) =
                command_logic::localized_title(&prepared.localizations, locale, &declaration.title)
            else {
                tracing::warn!(plugin = %prepared.id, command = %declaration.id, "插件命令翻译不可用");
                continue;
            };
            commands.push(PluginCommand {
                id: PluginCommandId {
                    plugin: prepared.id.as_str().to_owned(),
                    command: declaration.id.clone(),
                },
                title,
                keybinding: declaration.keybinding.clone(),
            });
        }
    }
    commands.sort_by(|left, right| left.id.cmp(&right.id));
    commands.dedup_by(|left, right| left.id == right.id);
    commands
}

/// The plugin “Action” has been compiled using the actual GPUI parser. Any conflicting binding
/// settings will be retained for diagnostic purposes, and will not be overwritten by existing
/// user-defined key mappings. The returned binding settings must be incorporated into the existing
/// Root keymap. It cannot be installed in a global GPUI keymap that takes precedence over normal
/// input operations.
pub(crate) fn plugin_shortcut_bindings(
    commands: &[PluginCommand],
    reserved: &[KeyBinding],
) -> (Vec<KeyBinding>, Vec<PluginShortcutIssue>) {
    let mut bindings = Vec::new();
    let mut issues = Vec::new();
    let mut occupied: Vec<String> = reserved
        .iter()
        .map(canonical_binding)
        .filter(|value| !value.is_empty())
        .collect();
    for command in commands {
        let Some(source) = command
            .keybinding
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        else {
            continue;
        };
        let issue = |reason| PluginShortcutIssue {
            id: command.id.clone(),
            binding: source.to_owned(),
            reason,
        };
        let predicate = match KeyBindingContextPredicate::parse("KerminalApp && !KerminalTextInput")
        {
            Ok(predicate) => Rc::new(predicate),
            Err(_) => {
                issues.push(issue("invalid_context"));
                continue;
            }
        };
        let normalized = crate::keybindings::normalize_legacy_binding(source);
        let action = PluginCommandAction {
            id: command.id.clone(),
        };
        let os = crate::keybindings::KeybindingPlatform::current().operating_system();
        let binding = match KeyBinding::load_with_os(
            &normalized,
            Box::new(action),
            Some(predicate),
            false,
            None,
            &DummyKeyboardMapper,
            os,
        ) {
            Ok(binding) if !binding.keystrokes().is_empty() => binding,
            _ => {
                issues.push(issue("invalid_binding"));
                continue;
            }
        };
        let canonical = canonical_binding(&binding);
        if occupied
            .iter()
            .any(|other| command_logic::sequences_overlap(other, &canonical))
        {
            issues.push(issue("conflict"));
            continue;
        }
        occupied.push(canonical);
        bindings.push(binding);
    }
    (bindings, issues)
}

/// When using GPUI, the actual parsing result takes into account the combination of keys. Instead of treating keys with different aliases or case differences as separate bindings.
fn canonical_binding(binding: &KeyBinding) -> String {
    let os = crate::keybindings::KeybindingPlatform::current().operating_system();
    binding
        .keystrokes()
        .iter()
        .map(|stroke| stroke.unparse(os))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Select the locale used by the plugin resources from the current language. The English version can still fallback to the en locale required in the manifest.
pub(crate) fn plugin_command_locale() -> &'static str {
    match crate::locale::current_language() {
        crate::locale::UiLanguage::ZhCn => "zh-CN",
        crate::locale::UiLanguage::EnUs => "en-US",
    }
}

/// Only the host ID corresponding to the specified target type is retrieved. Local configurations, paths, and credentials are not copied into the events or RPC messages.
fn target_host_id(target: &WorkspaceTargetRef) -> Option<String> {
    match target {
        WorkspaceTargetRef::Ssh { host_id }
        | WorkspaceTargetRef::Telnet { host_id }
        | WorkspaceTargetRef::Serial { host_id }
        | WorkspaceTargetRef::DockerContainer { host_id, .. }
        | WorkspaceTargetRef::PluginHost { host_id } => Some(host_id.as_str().to_owned()),
        WorkspaceTargetRef::Local { .. } | WorkspaceTargetRef::Unavailable { .. } => None,
    }
}

impl RootView {
    /// After setting the snapshot replacement, the plugin binding will be recreated. Any conflicts will only disable the corresponding shortcut keys, but commands can still be executed from the panel.
    pub(super) fn install_plugin_command_bindings(&mut self) {
        let commands = plugin_commands(&self.services.external_plugins, plugin_command_locale());
        let issues = self.keybinding_runtime.install_plugin_commands(&commands);
        for issue in &issues {
            tracing::warn!(plugin = %issue.id.plugin, command = %issue.id.command, binding = %issue.binding, reason = issue.reason, "插件快捷键未安装");
        }
        if !issues.is_empty() {
            self.status = Some(crate::locale::text(
                "部分插件快捷键无效或与已有快捷键冲突，可从命令面板执行。",
                "Some plugin shortcuts are invalid or conflict with existing shortcuts. Use the command palette.",
            ));
        }
    }

    /// When shortcut keys are activated, they specify a fixed target. The command panel, on the other hand, uses the invocation that was captured when it was opened.
    pub(super) fn run_external_plugin_command(
        &mut self,
        id: PluginCommandId,
        cx: &mut Context<Self>,
    ) {
        let context = self.capture_plugin_command_context();
        self.run_plugin_command(PluginCommandInvocation { id, context }, cx);
    }

    /// The file host is set to the frozen target, and the terminal is set to the specific focus pane. No sidebar or other panes are used to complement the plugin context.
    /// @author kongweiguang
    pub(crate) fn capture_plugin_command_context(&self) -> PluginCommandContext {
        let tab_id = self.visible_workspace_tab_id();
        let host = tab_id.as_ref().and_then(|tab_id| {
            let snapshot = self.workspace_controller.as_ref()?.snapshot();
            let tab = snapshot
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == tab_id)?;
            match tab {
                WorkspaceSessionTab::Terminal { layout, .. } => {
                    let pane_id = snapshot
                        .focused_pane_id
                        .as_ref()
                        .filter(|id| layout.contains_pane(id))?;
                    let pane = snapshot
                        .terminal_panes
                        .iter()
                        .find(|pane| &pane.id == pane_id)?;
                    let host = target_host_id(pane.target.as_ref()?)?;
                    if pane
                        .remote_host_id
                        .as_ref()
                        .is_some_and(|id| id.as_str() != host)
                    {
                        None
                    } else {
                        Some(host)
                    }
                }
                WorkspaceSessionTab::FileWorkspace { target, .. }
                | WorkspaceSessionTab::WorkspaceFile { target, .. } => target_host_id(target),
                WorkspaceSessionTab::SftpTransfer { .. }
                | WorkspaceSessionTab::Extension { .. }
                | WorkspaceSessionTab::Unsupported { .. } => None,
            }
        });
        PluginCommandContext {
            tab: tab_id.map(|id| id.as_str().to_owned()),
            host,
        }
    }

    /// Only commands that still belong to the frozen directory are executed. Asynchronous requests carry plugins, commands, and context that were determined at the time of triggering.
    pub(crate) fn run_plugin_command(
        &mut self,
        invocation: PluginCommandInvocation,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested {
            return;
        }
        let id = invocation.id.clone();
        let declared = self.services.external_plugins.iter().any(|plugin| {
            plugin.id.as_str() == id.plugin
                && plugin.package.manifest.id == id.plugin
                && plugin
                    .package
                    .manifest
                    .contributes
                    .commands
                    .iter()
                    .any(|command| command.id == id.command)
        });
        let Some(runtime) = self
            .services
            .external_plugin_runtime
            .clone()
            .filter(|_| declared)
        else {
            self.status = Some(crate::locale::text(
                "插件命令不可用，请检查插件状态。",
                "The plugin command is unavailable. Check the plugin status.",
            ));
            cx.notify();
            return;
        };
        let Ok(plugin_id) = PluginId::parse(&id.plugin) else {
            self.status = Some(crate::locale::text(
                "插件命令身份无效。",
                "The plugin command identity is invalid.",
            ));
            cx.notify();
            return;
        };
        let cancellation = CancellationToken::new();
        let Some(sequence) = self
            .plugin_commands
            .commands
            .begin(id.clone(), cancellation.clone().drop_guard())
        else {
            self.status = Some(crate::locale::text(
                "该插件命令正在执行。",
                "This plugin command is already running.",
            ));
            cx.notify();
            return;
        };
        let mut context = Map::new();
        if let Some(tab) = invocation.context.tab {
            context.insert("tab".into(), Value::String(tab));
        }
        if let Some(host) = invocation.context.host {
            context.insert("host".into(), Value::String(host));
        }
        let params = json!({"command": id.command, "context": context});
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let executor = self.services.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |token| async move {
                    if token.is_cancelled() {
                        return Err(AppError::cancelled("插件命令已取消"));
                    }
                    let response = runtime
                        .call_plugin(plugin_id, "command.run".to_owned(), params, deadline, token)
                        .await?;
                    if response.is_object() {
                        Ok(())
                    } else {
                        Err(AppError::invalid("插件命令返回值无效"))
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.plugin_commands.commands.finish(&id, sequence)
                    || root.host_shutdown_requested
                {
                    return;
                }
                if let Err(error) = result
                    && error.public_code() != PublicErrorCode::Cancelled
                {
                    root.status = Some(crate::locale::text(
                        format!("插件命令执行失败：{}", error.public_message()),
                        format!("The plugin command failed: {}", error.public_message()),
                    ));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// After the actual tag switching is completed, the item is added to the queue. Duplication prevention mechanisms are used, along with bounded queues, to avoid duplicate notifications. Unbounded queuing capabilities also ensure that messages can be processed without any overflow issues.
    pub(super) fn publish_plugin_tab_changed(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested || self.services.plugin_events.is_none() {
            return;
        }
        let tab = self
            .visible_workspace_tab_id()
            .map(|id| id.as_str().to_owned());
        match self.plugin_commands.events.enqueue(
            tab,
            Instant::now() + EVENT_TIMEOUT,
            MAX_PENDING_EVENTS,
        ) {
            command_logic::EnqueueResult::Unchanged => return,
            command_logic::EnqueueResult::Full => {
                self.status = Some(crate::locale::text(
                    "插件标签事件队列已满。",
                    "The plugin tab event queue is full.",
                ));
                cx.notify();
                return;
            }
            command_logic::EnqueueResult::Queued => {}
        }
        self.start_next_plugin_tab_event(cx);
    }

    /// Events are sent in the same window in the order of submission; each call has its own deadline and a cancellation token that the window possesses.
    fn start_next_plugin_tab_event(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested {
            return;
        }
        let Some(events) = self.services.plugin_events.clone() else {
            return;
        };
        let cancellation = CancellationToken::new();
        let (sequence, tab, deadline) = match self
            .plugin_commands
            .events
            .begin(cancellation.clone().drop_guard())
        {
            Ok(Some(item)) => item,
            Ok(None) => return,
            Err(()) => {
                self.status = Some(crate::locale::text(
                    "插件标签事件序号已耗尽。",
                    "The plugin tab event sequence is exhausted.",
                ));
                cx.notify();
                return;
            }
        };
        let executor = self.services.executor.clone();
        cx.spawn(async move |this, cx| {
            let result: AppResult<()> = executor
                .run_cancellable(cancellation, move |token| async move {
                    if token.is_cancelled() {
                        return Err(AppError::cancelled("插件标签事件已取消"));
                    }
                    events
                        .publish_cancellable("tab.changed", json!({"tab": tab}), deadline, token)
                        .await
                        .map(|_| ())
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.plugin_commands.events.finish(sequence) {
                    return;
                }
                if root.host_shutdown_requested {
                    return;
                }
                if let Err(error) = result
                    && error.public_code() != PublicErrorCode::Cancelled
                {
                    root.status = Some(crate::locale::text(
                        "插件标签事件发送失败。",
                        "The plugin tab event could not be delivered.",
                    ));
                    cx.notify();
                }
                root.start_next_plugin_tab_event(cx);
            });
        })
        .detach();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_plugin_commands.rs"]
mod tests;
