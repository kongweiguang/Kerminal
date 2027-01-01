//! The directed regression of the plugin commands in their pure state; these tests do not launch windows or invoke plugin processes.
//!
//! @author kongweiguang

use std::{cell::Cell, collections::BTreeMap, rc::Rc, time::Instant};

use super::command_logic::{
    EnqueueResult, InFlight, PluginCommandContext, PluginCommandId, PluginCommandInvocation,
    TabEventQueue, localized_title, sequences_overlap,
};

/// The identity verification process involves both plugin-based methods and local commands. This ensures that dependencies are not based solely on arbitrary titles.
fn command(plugin: &str, name: &str) -> PluginCommandId {
    PluginCommandId {
        plugin: plugin.to_owned(),
        command: name.to_owned(),
    }
}

/// Observe the resource release. Verify that canceling actually affects the original request, and that late acknowledgments will not trigger the release of new requests.
struct TrackedDrop(Rc<Cell<usize>>);

impl Drop for TrackedDrop {
    /// Use counting to simulate the release of cancel tokens, avoiding tests that rely on the runtime or desktop environment.
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

/// Fallback is prioritized for non-empty localizations. In case of missing or blank values, English will be used as a fallback option. For general titles, no translation keys are required.
#[test]
fn command_titles_resolve_locale_and_fallback() {
    let translations = BTreeMap::from([
        (
            "zh-CN".to_owned(),
            BTreeMap::from([
                ("open".to_owned(), "打开".to_owned()),
                ("save".to_owned(), " ".to_owned()),
            ]),
        ),
        (
            "en".to_owned(),
            BTreeMap::from([
                ("open".to_owned(), "Open".to_owned()),
                ("save".to_owned(), "Save".to_owned()),
            ]),
        ),
    ]);
    assert_eq!(
        localized_title(&translations, "zh-CN", "%open%").as_deref(),
        Some("打开")
    );
    assert_eq!(
        localized_title(&translations, "zh-CN", "%save%").as_deref(),
        Some("Save")
    );
    assert_eq!(
        localized_title(&translations, "fr", "%open%").as_deref(),
        Some("Open")
    );
    assert_eq!(
        localized_title(&translations, "zh-CN", "Literal title").as_deref(),
        Some("Literal title")
    );
    assert_eq!(localized_title(&translations, "zh-CN", "%missing%"), None);
    assert_eq!(localized_title(&translations, "zh-CN", "   "), None);
}

/// Conflicts occur when both the same key position and the complete prefix on either side are used simultaneously. Therefore, regular text prefixes should not be misjudged as conflicting elements.
#[test]
fn shortcut_conflicts_require_whole_stroke_boundaries() {
    assert!(sequences_overlap("ctrl-a", "ctrl-a"));
    assert!(sequences_overlap("ctrl-a", "ctrl-a ctrl-b"));
    assert!(sequences_overlap("ctrl-a ctrl-b", "ctrl-a"));
    assert!(!sequences_overlap("ctrl-a", "ctrl-alt-a"));
    assert!(!sequences_overlap("ctrl-a ctrl-b", "ctrl-a ctrl-c"));
}

/// The plugin identity and command identity both participate in concurrent gatekeeping. It is not possible to block other plugins due to the same name.
#[test]
fn duplicate_command_is_rejected_without_blocking_other_identities() {
    let mut active = InFlight::default();
    let a = command("example.one", "open");
    let b = command("example.two", "open");
    let c = command("example.one", "save");
    assert!(active.begin(a.clone(), ()).is_some());
    assert!(active.begin(a, ()).is_none());
    assert!(active.begin(b, ()).is_some());
    assert!(active.begin(c, ()).is_some());
}

/// The old responses between canceling and retrying should not be lifted for the new call to the gate, nor should the newly canceled tokens be released.
#[test]
fn old_completion_cannot_finish_a_retried_command() {
    let count = Rc::new(Cell::new(0));
    let mut active = InFlight::default();
    let id = command("example.one", "open");
    let first = active
        .begin(id.clone(), TrackedDrop(count.clone()))
        .unwrap();
    active.clear();
    assert_eq!(count.get(), 1);
    let second = active
        .begin(id.clone(), TrackedDrop(count.clone()))
        .unwrap();
    assert_ne!(first, second);
    assert!(!active.finish(&id, first));
    assert_eq!(count.get(), 1);
    assert!(active.finish(&id, second));
    assert_eq!(count.get(), 2);
    assert!(!active.finish(&id, second));
}

/// The captured panel targets will not be replaced by any subsequent activity tags or host changes.
#[test]
fn invocation_keeps_the_original_context() {
    let mut live = PluginCommandContext {
        tab: Some("tab-a".to_owned()),
        host: Some("host-a".to_owned()),
    };
    let invocation = PluginCommandInvocation {
        id: command("example.one", "open"),
        context: live.clone(),
    };
    live.tab = Some("tab-b".to_owned());
    live.host = None;
    assert_eq!(invocation.context.tab.as_deref(), Some("tab-a"));
    assert_eq!(invocation.context.host.as_deref(), Some("host-a"));
}

/// Tag changes are sent in the order they are submitted. Duplicate values are eliminated. If the queue is full, the last target that was received will not be changed prematurely.
#[test]
fn tab_events_are_ordered_deduplicated_and_bounded() {
    let mut queue = TabEventQueue::default();
    let deadline = Instant::now();
    assert_eq!(
        queue.enqueue(Some("a".into()), deadline, 1),
        EnqueueResult::Queued
    );
    let (first, tab, _) = queue.begin(()).unwrap().unwrap();
    assert_eq!(tab.as_deref(), Some("a"));
    assert_eq!(
        queue.enqueue(Some("b".into()), deadline, 1),
        EnqueueResult::Queued
    );
    assert_eq!(
        queue.enqueue(Some("b".into()), deadline, 1),
        EnqueueResult::Unchanged
    );
    assert_eq!(
        queue.enqueue(Some("c".into()), deadline, 1),
        EnqueueResult::Full
    );
    assert!(queue.begin(()).unwrap().is_none());
    assert!(queue.finish(first));
    let (second, tab, _) = queue.begin(()).unwrap().unwrap();
    assert_eq!(tab.as_deref(), Some("b"));
    assert_eq!(
        queue.enqueue(Some("c".into()), deadline, 1),
        EnqueueResult::Queued
    );
    assert!(queue.finish(second));
    let (third, tab, _) = queue.begin(()).unwrap().unwrap();
    assert_eq!(tab.as_deref(), Some("c"));
    assert!(queue.finish(third));
}

/// After it is disabled, the resources used for sending activity notifications will be released. However, old event receipts cannot be used to trigger new notifications in the queue.
#[test]
fn cancelled_tab_event_does_not_finish_its_successor() {
    let count = Rc::new(Cell::new(0));
    let mut queue = TabEventQueue::default();
    let deadline = Instant::now();
    assert_eq!(queue.enqueue(None, deadline, 2), EnqueueResult::Queued);
    let (old, tab, _) = queue.begin(TrackedDrop(count.clone())).unwrap().unwrap();
    assert_eq!(tab, None);
    queue.clear();
    assert_eq!(count.get(), 1);
    assert_eq!(queue.enqueue(None, deadline, 2), EnqueueResult::Queued);
    let (new, _, _) = queue.begin(TrackedDrop(count.clone())).unwrap().unwrap();
    assert_ne!(old, new);
    assert!(!queue.finish(old));
    assert_eq!(count.get(), 1);
    assert!(queue.finish(new));
    assert_eq!(count.get(), 2);
}

/// When entering the cleanup phase, it is necessary to revoke both commands and tag deliveries simultaneously, rather than just discarding the queue of items waiting to be sent.
#[test]
fn root_command_state_cancels_inflight_commands_and_events() {
    use tokio_util::sync::CancellationToken;
    let mut state = super::PluginCommandState::default();
    let command_token = CancellationToken::new();
    let event_token = CancellationToken::new();
    assert!(
        state
            .commands
            .begin(
                command("fixture.commands", "open"),
                command_token.clone().drop_guard()
            )
            .is_some()
    );
    assert_eq!(
        state.events.enqueue(Some("tab".into()), Instant::now(), 1),
        EnqueueResult::Queued
    );
    assert!(
        state
            .events
            .begin(event_token.clone().drop_guard())
            .unwrap()
            .is_some()
    );
    state.cancel();
    assert!(command_token.is_cancelled());
    assert!(event_token.is_cancelled());
}
