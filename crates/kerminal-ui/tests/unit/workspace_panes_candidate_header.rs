//! The UI for fixing and canceling the title bar of the split pane has been restored.
//!
//! Background: When split pane measurement or session creation does not improve, the old
//! implementation uses a full transparent shield and hidden title buttons to "lock" the
//! interaction. As a result, the cancel button and the close entry are combined into one, leaving
//! users to wait indefinitely. Here, we use real Kit controls to verify that the cancel button
//! remains in its original position, and the close of the candidate pane follows the same logic as
//! a regular close operation, returning to the root state.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc};

use gpui_kit::{
    AnyElement, Bounds, Context, ElementId, Entity, Pixels, Subscription, TestAppContext,
    VisualTestContext, Window, div, prelude::*, px, size,
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    workspace::{SplitDirection, TerminalLayoutNode},
};

use super::{
    PaneBroadcastProjection, PaneHeaderProjection, PaneRecordingAction, PaneRecordingProjection,
    SplitCandidatePreview, SplitCandidateProbeContext, WorkspacePaneEvent,
    WorkspacePaneRecordingEvent, WorkspacePanes,
};

/// The test terminal canvas does not create a session; it only occupies the leaf content area.
fn render_terminal(
    _: &PaneId,
    _: Option<SplitCandidateProbeContext>,
    _: &mut Window,
    _: &mut Context<'_, WorkspacePanes>,
) -> AnyElement {
    div().child("terminal").into_any_element()
}

/// The title bar remains available in the split pane, resembling the toolbar of the actual Ready pane.
fn pane_header(pane: &PaneId) -> PaneHeaderProjection {
    PaneHeaderProjection {
        title: pane.as_str().into(),
        split_enabled: true,
        session_action: None,
        host_picker: None,
        broadcast: PaneBroadcastProjection::default(),
        recording: Default::default(),
        session_disconnected: false,
        candidate_failed: false,
    }
}

fn split_layout(source: &PaneId, candidate: &PaneId) -> TerminalLayoutNode {
    TerminalLayoutNode::Split {
        id: "split-candidate-test".to_owned(),
        direction: SplitDirection::Horizontal,
        children: vec![
            TerminalLayoutNode::Pane {
                pane_id: source.clone(),
            },
            TerminalLayoutNode::Pane {
                pane_id: candidate.clone(),
            },
        ],
        sizes: None,
    }
}

/// Take snapshots of the accessibility areas from the actual Kit Button; any missing or invisible areas will result in a direct failure.
fn button_bounds(visual: &mut VisualTestContext, id: &str) -> Bounds<Pixels> {
    visual.run_until_parked();
    visual.update(|window, cx| window.draw(cx).clear(cx));
    let id: ElementId = id.to_owned().into();
    visual.update(|window, _| {
        let snapshot = gpui_kit::base::test_support::find(window, &[], &id).unwrap_or_else(|| {
            panic!(
                "button {id:?} missing: {}",
                gpui_kit::base::test_support::registered_paths(window)
            )
        });
        assert!(snapshot.visible(), "button {id:?} must be visible");
        snapshot.bounds()
    })
}

/// The button in the title bar during the candidate selection period must not disappear or move to a position where it becomes inaccessible. When the candidate panel is closed, a “Close” action must be triggered.
#[gpui_kit::test]
fn pending_split_keeps_header_controls_and_closes_candidate(app: &mut TestAppContext) {
    let source = PaneId::new();
    let candidate = PaneId::new();
    app.update(crate::init);

    let mounted: Rc<RefCell<Option<Entity<WorkspacePanes>>>> = Rc::new(RefCell::new(None));
    let events: Rc<RefCell<Vec<WorkspacePaneEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let subscriptions: Rc<RefCell<Option<Subscription>>> = Rc::new(RefCell::new(None));

    let mounted_for_view = Rc::clone(&mounted);
    let events_for_view = Rc::clone(&events);
    let subscriptions_for_view = Rc::clone(&subscriptions);
    let source_for_view = source.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let panes = cx.new(|_| {
            WorkspacePanes::new(
                TerminalLayoutNode::Pane {
                    pane_id: source_for_view.clone(),
                },
                source_for_view,
                render_terminal,
                pane_header,
            )
        });
        *mounted_for_view.borrow_mut() = Some(panes.clone());
        *subscriptions_for_view.borrow_mut() = Some(cx.subscribe(
            &panes,
            move |_, _: Entity<WorkspacePanes>, event: &WorkspacePaneEvent, _| {
                events_for_view.borrow_mut().push(event.clone());
            },
        ));
        gpui_kit::base::Root::new(panes, window, cx)
    });
    visual.simulate_resize(size(px(960.), px(600.)));
    visual.run_until_parked();

    let panes = mounted
        .borrow()
        .clone()
        .expect("WorkspacePanes mounted into the test window");
    let preview = SplitCandidatePreview {
        operation_id: "candidate-header-operation".to_owned(),
        tab_id: TabId::new(),
        source_pane_id: source.clone(),
        pane_id: candidate.clone(),
    };
    let layout = split_layout(&source, &candidate);
    let preview_for_view = preview.clone();
    let source_for_view = source.clone();
    visual.update(move |_, app| {
        panes.update(app, |panes, cx| {
            // The locked parameters remain the same as those during the measurement period. It has been confirmed that the lock no longer affects the accessibility of the title bar.
            panes.set_projection(
                layout,
                source_for_view,
                Some(preview_for_view),
                None,
                true,
                cx,
            );
        });
    });
    visual.run_until_parked();

    let close = button_bounds(visual, &format!("pane-close-{}", candidate.as_str()));
    button_bounds(
        visual,
        &format!("pane-split-horizontal-after-{}-trigger", source.as_str()),
    );
    button_bounds(
        visual,
        &format!("pane-split-vertical-after-{}-trigger", candidate.as_str()),
    );
    button_bounds(visual, &format!("pane-more-actions-{}", source.as_str()));
    let candidate_more_id: ElementId = format!("pane-more-actions-{}", candidate.as_str()).into();
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::find(window, &[], &candidate_more_id).is_none(),
            "candidate preview pane must not render the more-actions menu trigger"
        );
    });
    assert!(
        visual.debug_bounds("rr-workspace-pane-prepare").is_some(),
        "candidate status badge must occupy its own slot instead of replacing controls"
    );

    visual.simulate_click(close.center(), Default::default());
    visual.run_until_parked();
    assert!(
        events.borrow().iter().any(|event| matches!(
            event,
            WorkspacePaneEvent::Close(pane_id) if *pane_id == candidate
        )),
        "candidate close must reach Root as the normal close intent"
    );
}

/// The split pane header recording button must be rendered differently in three states: unrecorded,
/// switching, and recording. It is not allowed to duplicate the GPUI hover effect on the button,
/// which could cause a panic when starting the recording. Additionally, the button should clearly
/// indicate whether the recording is starting or stopping.
///
/// @author kongweiguang
#[gpui_kit::test]
fn recording_button_renders_and_toggles_across_states(app: &mut TestAppContext) {
    use kerminal_application::sessions::logging::SessionLogFormat;

    let pane = PaneId::new();
    app.update(crate::init);

    let recording_state = Rc::new(RefCell::new(PaneRecordingProjection {
        available: true,
        active: false,
        pending: false,
        format: None,
    }));
    let mounted: Rc<RefCell<Option<Entity<WorkspacePanes>>>> = Rc::new(RefCell::new(None));
    let events: Rc<RefCell<Vec<WorkspacePaneRecordingEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let subscription: Rc<RefCell<Option<Subscription>>> = Rc::new(RefCell::new(None));

    let mounted_for_view = Rc::clone(&mounted);
    let events_for_view = Rc::clone(&events);
    let subscription_for_view = Rc::clone(&subscription);
    let recording_for_header = Rc::clone(&recording_state);
    let pane_for_view = pane.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let panes = cx.new(|_| {
            WorkspacePanes::new(
                TerminalLayoutNode::Pane {
                    pane_id: pane_for_view.clone(),
                },
                pane_for_view,
                render_terminal,
                move |pane_id| PaneHeaderProjection {
                    title: pane_id.as_str().into(),
                    split_enabled: true,
                    session_action: None,
                    host_picker: None,
                    broadcast: PaneBroadcastProjection::default(),
                    recording: *recording_for_header.borrow(),
                    session_disconnected: false,
                    candidate_failed: false,
                },
            )
        });
        *mounted_for_view.borrow_mut() = Some(panes.clone());
        *subscription_for_view.borrow_mut() = Some(cx.subscribe(
            &panes,
            move |_, _: Entity<WorkspacePanes>, event: &WorkspacePaneRecordingEvent, _| {
                events_for_view.borrow_mut().push(event.clone());
            },
        ));
        gpui_kit::base::Root::new(panes, window, cx)
    });
    visual.simulate_resize(size(px(960.), px(600.)));
    visual.run_until_parked();

    let panes = mounted
        .borrow()
        .clone()
        .expect("WorkspacePanes mounted into the test window");
    let button_id = format!("pane-recording-{}", pane.as_str());

    // 1. Unrecorded state: The render is normal, and the default recording can be initiated by left-clicking.
    let idle_bounds = button_bounds(visual, &button_id);
    visual.simulate_click(idle_bounds.center(), Default::default());
    visual.run_until_parked();
    assert_eq!(
        events.borrow().as_slice(),
        &[WorkspacePaneRecordingEvent {
            pane_id: pane.clone(),
            action: PaneRecordingAction::ToggleDefault,
        }]
    );

    // 2. Switch to the busy state (pending): The Spinner will be displayed, and the render will not crash.
    *recording_state.borrow_mut() = PaneRecordingProjection {
        available: true,
        active: false,
        pending: true,
        format: None,
    };
    visual.update(|_, app| panes.update(app, |_, cx| cx.notify()));
    let _ = button_bounds(visual, &button_id);

    // 3. In the render state: Using the custom red dot capsule style. The render should not trigger the hover style, as it has already been set.
    for format in [SessionLogFormat::PlainText, SessionLogFormat::AsciicastV2] {
        *recording_state.borrow_mut() = PaneRecordingProjection {
            available: true,
            active: true,
            pending: false,
            format: Some(format),
        };
        visual.update(|_, app| panes.update(app, |_, cx| cx.notify()));
        let active_bounds = button_bounds(visual, &button_id);
        events.borrow_mut().clear();
        visual.simulate_click(active_bounds.center(), Default::default());
        visual.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            &[WorkspacePaneRecordingEvent {
                pane_id: pane.clone(),
                action: PaneRecordingAction::Stop,
            }]
        );
    }
}
