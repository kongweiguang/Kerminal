//! Verified the number of tags, group targets, and the name of the new group.
//!
//! @author kongweiguang

use super::{
    GroupTitleError, PendingTabReveal, TabDropPlacement, TabRevealReason,
    WorkspaceCloseBatchIntent, WorkspaceFileTabAction, WorkspaceNameEditKeyAction,
    WorkspaceNameEditTarget, WorkspaceTabEvent, WorkspaceTabGroupProjection, WorkspaceTabKind,
    WorkspaceTabProjection, WorkspaceTabTrackSection, WorkspaceTabs, WorkspaceTabsCreateEvent,
    append_shared_sftp_workbench_projection, capture_workspace_name_edit_key, group_color_presets,
    group_header_drop_event, hsla_to_custom_hex, invalidate_tab_reveal_for_group_change,
    minimal_active_tab_reveal_offset, next_tab_drag_scroll_offset,
    partition_transient_tabs_close_batch, reconcile_active_tab_reveal_projection,
    should_enable_ungrouped_drop_target, should_show_workspace_group_header, tab_drop_event,
    tab_drop_placement, take_workspace_name_edit_key_action, trailing_tab_drop_event,
    validate_group_title, workspace_file_context_action_events, workspace_name_edit_event,
    workspace_tab_event_targets, workspace_tab_track_width_budget,
};
use gpui_kit::{Bounds, SharedString, point, px, size};
use kerminal_domain::identity::TabId;
use std::cell::Cell;

/// The actual viewport builder must be compressible and capable of independent cropping. Fixed
/// entries should not be obscured by wide tracks or boundaries. Only the layout projection is
/// verified here; the left-side collapse button and the right-side menu focus still require native
/// validation by the Root.
///
/// @author kongweiguang
#[test]
fn workspace_tab_viewport_shrinks_and_clips_without_navigation_slots() {
    use gpui_kit::{Overflow, Styled};

    let mut viewport = super::render::workspace_tabs_scroll_viewport();
    let style = viewport.style();

    assert_eq!(style.flex_grow, Some(1.));
    assert_eq!(style.flex_shrink, Some(1.));
    assert_eq!(style.min_size.width, Some(px(0.).into()));
    assert_eq!(style.overflow.x, Some(Overflow::Scroll));
    assert_eq!(style.overflow.y, Some(Overflow::Hidden));
}

/// The dropdown menu only appears when there are tags and trailing characters, and when there is actual overflow. Once it appears, it can be replaced with its own slots, and then the process can be terminated.
///
/// @author kongweiguang
#[test]
fn tab_picker_visibility_tracks_overflow_without_self_locking() {
    let should_show = super::render::workspace_tab_picker_should_show;

    assert!(!should_show(px(0.), false));
    assert!(should_show(px(1.), false));
    assert!(should_show(px(33.), true));
    assert!(!should_show(px(32.), true));
    assert!(!should_show(px(0.), true));
}

/// The main list retains all collapsed groups and ungrouped tags in the displayed order. Complete
/// titles, activity markers, and stable IDs are not filtered out. The menu snapshot is independent
/// of subsequent projection sorting, preventing errors when clicking on old menus and activating
/// incorrect tags with the new index.
///
/// @author kongweiguang
#[test]
fn tab_picker_keeps_collapsed_and_ungrouped_tabs_with_stable_identities() {
    let mut hidden = tab("tab-hidden", "完整而未省略的长标签标题", Some("group-b"));
    hidden.active = true;
    let mut tabs = WorkspaceTabs::new(vec![
        tab("tab-loose", "Loose", None),
        hidden,
        tab("tab-first", "First", Some("group-a")),
    ]);
    let mut collapsed = group("group-b", "Collapsed", 1);
    collapsed.collapsed = true;
    tabs.groups = vec![collapsed, group("group-a", "First group", 0)];
    tabs.show_tab_numbers = true;

    let captured = tabs
        .tab_picker_entries_with_groups()
        .into_iter()
        .map(|(id, title, active, _)| (id, title, active))
        .collect::<Vec<_>>();
    assert_eq!(
        captured,
        vec![
            (
                TabId::parse("tab-loose").unwrap(),
                SharedString::from("1  Loose"),
                false,
            ),
            (
                TabId::parse("tab-hidden").unwrap(),
                SharedString::from("2  完整而未省略的长标签标题"),
                true,
            ),
            (
                TabId::parse("tab-first").unwrap(),
                SharedString::from("3  First"),
                false,
            ),
        ]
    );

    tabs.projection.swap(0, 1);
    let after_swap = tabs.tab_picker_entries_with_groups();
    assert_eq!(captured[1].0.as_str(), "tab-hidden");
    assert_eq!(after_swap[0].0, captured[1].0);
    assert_eq!(captured[1].1.as_ref(), "2  完整而未省略的长标签标题");
    assert_eq!(after_swap[0].1.as_ref(), "1  完整而未省略的长标签标题");
}

/// Captures the original TabId from the right-click event on the file. Actions that involve other types of tags will not cause accidental modifications to the file.
///
/// @author kongweiguang
#[test]
fn workspace_file_context_actions_keep_stable_target_and_reject_other_kinds() {
    let tab_id = TabId::parse("file-tab-1").expect("valid file tab id");
    assert_eq!(
        workspace_file_context_action_events(&WorkspaceTabKind::WorkspaceFile, &tab_id),
        vec![
            WorkspaceTabEvent::FileAction {
                tab_id: tab_id.clone(),
                action: WorkspaceFileTabAction::CopyFullPath,
            },
            WorkspaceTabEvent::FileAction {
                tab_id: tab_id.clone(),
                action: WorkspaceFileTabAction::Reload,
            },
        ]
    );
    assert!(workspace_file_context_action_events(&WorkspaceTabKind::Terminal, &tab_id).is_empty());
    assert!(
        workspace_file_context_action_events(&WorkspaceTabKind::FileWorkspace, &tab_id).is_empty(),
        "宿主不能把打开菜单后变化的当前文档当作冻结目标"
    );
}

/// Shared SFTP temporary tags are only active when explicitly selected; when hidden, they still retain their persistent active state.
///
/// @author kongweiguang
#[test]
fn shared_sftp_workbench_projection_has_one_active_owner() {
    let workbench_id = TabId::parse("sftp-workbench").expect("valid tab ID");
    let mut persistent = tab("persistent-transfer", "Transfer", None);
    persistent.active = true;
    let mut active_projection = vec![persistent.clone()];

    assert!(append_shared_sftp_workbench_projection(
        &mut active_projection,
        &workbench_id,
        true,
    ));
    assert_eq!(active_projection.iter().filter(|tab| tab.active).count(), 1);
    let workbench_projection = active_projection
        .iter()
        .find(|tab| tab.id == workbench_id)
        .expect("workbench projection exists");
    assert!(workbench_projection.active);
    assert_eq!(workbench_projection.kind, WorkspaceTabKind::SftpWorkbench);
    assert!(workbench_projection.group_id.is_none());

    let mut hidden_projection = vec![persistent];
    assert!(append_shared_sftp_workbench_projection(
        &mut hidden_projection,
        &workbench_id,
        false,
    ));
    assert_eq!(hidden_projection.iter().filter(|tab| tab.active).count(), 1);
    let hidden_workbench = hidden_projection
        .iter()
        .find(|tab| tab.kind == WorkspaceTabKind::SftpWorkbench)
        .expect("hidden workbench projection exists");
    assert!(!hidden_workbench.active);
}

/// When closing multiple items at once, it’s necessary to remove those shared temporary tags from the persistent reducer’s list of eligible items. Additionally, such tags should not be treated as anchors or members of any group.
///
/// @author kongweiguang
#[test]
fn shared_sftp_workbench_close_batch_filters_only_the_temporary_target() {
    let keep = TabId::parse("keep-tab").expect("valid tab ID");
    let target = TabId::parse("target-tab").expect("valid tab ID");
    let workbench = TabId::parse("sftp-workbench").expect("valid tab ID");
    let intent = WorkspaceCloseBatchIntent::Others {
        keep_tab_id: keep.clone(),
        tab_ids: vec![target.clone(), workbench.clone()],
    };

    let (includes_workbench, persistent_intent) =
        partition_shared_sftp_workbench_close_batch(&intent, &workbench)
            .expect("workbench can be a close target");
    assert!(includes_workbench);
    assert_eq!(
        persistent_intent,
        WorkspaceCloseBatchIntent::Others {
            keep_tab_id: keep.clone(),
            tab_ids: vec![target.clone()],
        }
    );
    assert!(!workspace_tab_event_targets(
        &WorkspaceTabEvent::CloseBatch(persistent_intent.clone()),
        &workbench,
    ));
    assert!(workspace_tab_event_targets(
        &WorkspaceTabEvent::MoveToUngroupedEnd(workbench.clone()),
        &workbench,
    ));

    let only_workbench = WorkspaceCloseBatchIntent::Others {
        keep_tab_id: keep.clone(),
        tab_ids: vec![workbench.clone()],
    };
    let (includes_workbench, empty_persistent_intent) =
        partition_shared_sftp_workbench_close_batch(&only_workbench, &workbench)
            .expect("workbench can be the only close target");
    assert!(includes_workbench);
    assert!(empty_persistent_intent.tab_ids().is_empty());

    let invalid_anchor = WorkspaceCloseBatchIntent::ToRight {
        anchor_tab_id: workbench.clone(),
        tab_ids: vec![target],
    };
    assert!(partition_shared_sftp_workbench_close_batch(&invalid_anchor, &workbench).is_none());
    assert!(workspace_tab_event_targets(
        &WorkspaceTabEvent::CloseBatch(invalid_anchor),
        &workbench,
    ));
}

/// Batch closure can include temporary workstations, but the reducer only receives persistent tags;
/// group members and anchors must still exist in reality. The contract for temporary workstations
/// is only verified by external unit tests to avoid keeping `allow(dead_code)` packaging in
/// production code.
///
/// @author kongweiguang
fn partition_shared_sftp_workbench_close_batch(
    intent: &WorkspaceCloseBatchIntent,
    workbench_tab_id: &TabId,
) -> Option<(bool, WorkspaceCloseBatchIntent)> {
    let (removed, filtered) = partition_transient_tabs_close_batch(intent, &[workbench_tab_id])?;
    Some((!removed.is_empty(), filtered))
}

/// The measured bounds only adjust the distance of objects that are occluded; the labels that are already visible remain unchanged. Labels that are too wide will be aligned with the left edge.
///
/// @author kongweiguang
#[test]
fn active_tab_reveal_offset_is_minimal_and_handles_tabs_wider_than_viewport() {
    let viewport = Bounds {
        origin: point(px(100.), px(0.)),
        size: size(px(400.), px(36.)),
    };
    let current = point(px(-200.), px(0.));
    let visible = Bounds {
        origin: point(px(140.), px(0.)),
        size: size(px(180.), px(36.)),
    };
    assert_eq!(
        minimal_active_tab_reveal_offset(current, viewport, visible),
        current
    );

    let clipped_right = Bounds {
        origin: point(px(450.), px(0.)),
        size: size(px(180.), px(36.)),
    };
    assert_eq!(
        minimal_active_tab_reveal_offset(current, viewport, clipped_right),
        point(px(-330.), px(0.))
    );

    let clipped_left = Bounds {
        origin: point(px(40.), px(0.)),
        size: size(px(180.), px(36.)),
    };
    assert_eq!(
        minimal_active_tab_reveal_offset(current, viewport, clipped_left),
        point(px(-140.), px(0.))
    );

    let wider_than_viewport = Bounds {
        origin: point(px(60.), px(0.)),
        size: size(px(500.), px(36.)),
    };
    assert_eq!(
        minimal_active_tab_reveal_offset(current, viewport, wider_than_viewport),
        point(px(-160.), px(0.))
    );
}

/// Read-only tags are created using fixed IDs. The test only covers sorting projections, and no GPUI window needs to be created.
fn tab(id: &str, title: &str, group_id: Option<&str>) -> WorkspaceTabProjection {
    WorkspaceTabProjection {
        id: TabId::parse(id).expect("valid tab ID"),
        title: SharedString::from(title.to_owned()),
        group_id: group_id.map(str::to_owned),
        active: false,
        kind: WorkspaceTabKind::WorkspaceFile,
        layout: None,
    }
}

/// A reordering change for the same active ID discards the previous frame's measurement without applying the stale bounds delta to the new order.
fn group(id: &str, title: &str, order: usize) -> WorkspaceTabGroupProjection {
    WorkspaceTabGroupProjection {
        id: id.to_owned(),
        title: SharedString::from(title.to_owned()),
        color: None,
        collapsed: false,
        order,
    }
}

/// Changes in sorting for the same active ID will discard the measurements from the previous frame, but the old bounds delta values will not be used in the new order.
///
/// @author kongweiguang
#[test]
fn active_tab_reorder_invalidates_stale_measurement_without_new_reveal() {
    let mut active = tab("tab-active", "Active", None);
    active.active = true;
    let other = tab("tab-other", "Other", None);
    let current_projection = vec![active.clone(), other.clone()];
    let next_projection = vec![other, active];
    let captured = PendingTabReveal {
        tab_id: TabId::parse("tab-active").expect("valid tab ID"),
        generation: 4,
        expected_offset: point(px(-120.), px(0.)),
        reason: TabRevealReason::ActiveSelection,
    };
    let mut generation = captured.generation;
    let mut pending = Some(captured.clone());

    reconcile_active_tab_reveal_projection(
        &current_projection,
        &next_projection,
        &mut generation,
        &mut pending,
        point(px(-120.), px(0.)),
    );

    assert_eq!(generation, captured.generation + 1);
    assert!(pending.is_none());
}

/// Changes in the grouping/folding layout of the same active ID only invalidate the old measurements, and automatic scrolling is not triggered due to these layout changes.
///
/// @author kongweiguang
#[test]
fn group_projection_change_invalidates_stale_measurement_without_new_reveal() {
    let current_groups = vec![group("group-a", "A", 0)];
    let mut collapsed_group = group("group-a", "A", 0);
    collapsed_group.collapsed = true;
    let next_groups = vec![collapsed_group];
    let captured = PendingTabReveal {
        tab_id: TabId::parse("tab-active").expect("valid tab ID"),
        generation: 9,
        expected_offset: point(px(-220.), px(0.)),
        reason: TabRevealReason::ActiveSelection,
    };
    let mut generation = captured.generation;
    let mut pending = Some(captured.clone());

    invalidate_tab_reveal_for_group_change(
        &current_groups,
        &next_groups,
        &mut generation,
        &mut pending,
    );

    assert_eq!(generation, captured.generation + 1);
    assert!(pending.is_none());
}

/// Snapshots in the same group will not invalidate the requests to be measured. Repeated refreshes should not cause visible scrolling changes.
///
/// @author kongweiguang
#[test]
fn unchanged_group_projection_preserves_pending_reveal() {
    let groups = vec![group("group-a", "A", 0)];
    let captured = PendingTabReveal {
        tab_id: TabId::parse("tab-active").expect("valid tab ID"),
        generation: 5,
        expected_offset: point(px(-90.), px(0.)),
        reason: TabRevealReason::ActiveSelection,
    };
    let mut generation = captured.generation;
    let mut pending = Some(captured.clone());

    invalidate_tab_reveal_for_group_change(&groups, &groups, &mut generation, &mut pending);

    assert_eq!(generation, captured.generation);
    let current = pending.expect("unchanged groups preserve request");
    assert_eq!(current.tab_id, captured.tab_id);
    assert_eq!(current.generation, captured.generation);
    assert_eq!(current.expected_offset, captured.expected_offset);
}

/// Repetitive snapshots with no changes retain the same request, preventing regular refreshes from consuming data that should be processed in the next frame.
///
/// @author kongweiguang
#[test]
fn unchanged_tab_projection_preserves_pending_reveal() {
    let mut active = tab("tab-active", "Active", None);
    active.active = true;
    let projection = vec![active];
    let captured = PendingTabReveal {
        tab_id: TabId::parse("tab-active").expect("valid tab ID"),
        generation: 3,
        expected_offset: point(px(-80.), px(0.)),
        reason: TabRevealReason::ActiveSelection,
    };
    let mut generation = captured.generation;
    let mut pending = Some(captured.clone());

    reconcile_active_tab_reveal_projection(
        &projection,
        &projection,
        &mut generation,
        &mut pending,
        point(px(-80.), px(0.)),
    );

    assert_eq!(generation, captured.generation);
    let current = pending.expect("unchanged projection preserves request");
    assert_eq!(current.tab_id, captured.tab_id);
    assert_eq!(current.generation, captured.generation);
    assert_eq!(current.expected_offset, captured.expected_offset);
}

/// The title update does not change the stabilization order or visibility of the elements. Keyboard input requests are retained, but the current state is replaced with a new one, allowing the next frame to recalculate the projection boundaries.
///
/// @author kongweiguang
#[test]
fn metadata_projection_change_retags_pending_keyboard_reveal() {
    let mut active = tab("tab-active", "Active", None);
    active.active = true;
    let focused = tab("tab-focused", "Focused", None);
    let current_projection = vec![active, focused];
    let mut next_projection = current_projection.clone();
    next_projection[1].title = "Renamed focused terminal".into();
    let captured = PendingTabReveal {
        tab_id: TabId::parse("tab-focused").expect("valid tab ID"),
        generation: 8,
        expected_offset: point(px(-140.), px(0.)),
        reason: TabRevealReason::KeyboardFocus,
    };
    let mut generation = captured.generation;
    let mut pending = Some(captured.clone());

    reconcile_active_tab_reveal_projection(
        &current_projection,
        &next_projection,
        &mut generation,
        &mut pending,
        point(px(-140.), px(0.)),
    );

    let request = pending.expect("metadata refresh keeps the valid keyboard target");
    assert_eq!(generation, captured.generation + 1);
    assert_eq!(request.tab_id, captured.tab_id);
    assert_eq!(request.generation, generation);
    assert_eq!(request.expected_offset, captured.expected_offset);
    assert_eq!(request.reason, TabRevealReason::KeyboardFocus);
}

/// A new request is only created when the active ID changes. The offset at that time is captured for manual scrolling of the stale gate.
///
/// @author kongweiguang
#[test]
fn active_identity_change_creates_one_reveal_for_new_tab() {
    let mut previous = tab("tab-old", "Old", None);
    previous.active = true;
    let mut next = tab("tab-new", "New", None);
    next.active = true;
    let current_projection = vec![previous];
    let next_projection = vec![next];
    let expected_offset = point(px(-340.), px(0.));
    let mut generation = 6;
    let mut pending = None;

    reconcile_active_tab_reveal_projection(
        &current_projection,
        &next_projection,
        &mut generation,
        &mut pending,
        expected_offset,
    );

    let request = pending.expect("new active identity schedules reveal");
    assert_eq!(generation, 7);
    assert_eq!(
        request.tab_id,
        TabId::parse("tab-new").expect("valid tab ID")
    );
    assert_eq!(request.generation, generation);
    assert_eq!(request.expected_offset, expected_offset);
}

/// The nine preset colors in the color selection menu are arranged in a stable order. The default value is `None` – this serves to clear any custom or preset emphasized colors.
///
/// @author kongweiguang
#[test]
fn group_color_presets_keep_complete_palette_order() {
    let colors = group_color_presets()
        .into_iter()
        .map(|(_, _, color)| color)
        .collect::<Vec<_>>();

    assert_eq!(
        colors,
        vec![
            None,
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Blue),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Pink),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Purple),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Mint),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Amber),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Teal),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Orange),
            Some(kerminal_application::workspace::WorkspaceTabGroupColor::Gray),
        ]
    );
}

/// Only those groups with a real name will display a group title. Tags that are not grouped will always be displayed as regular tags, without any special “ungrouped” headers being generated.
///
/// @author kongweiguang
#[test]
fn workspace_group_header_visibility_never_shows_header_for_ungrouped_tabs() {
    assert!(should_show_workspace_group_header(
        Some("group-a"),
        true,
        false,
        false
    ));
    assert!(!should_show_workspace_group_header(None, true, true, false));
    assert!(!should_show_workspace_group_header(None, true, false, true));
    assert!(!should_show_workspace_group_header(
        None, true, false, false
    ));
    assert!(!should_show_workspace_group_header(
        None, false, true, false
    ));
    assert!(!should_show_workspace_group_header(
        None, false, false, true
    ));
    assert!(!should_show_workspace_group_header(
        None, false, false, false
    ));
}

/// The overflow dragging slot is only activated when there are named groups available and during periods of active dragging. In the idle state, it does not occupy any track space.
///
/// @author kongweiguang
#[test]
fn ungrouped_drop_target_requires_groups_and_active_drag() {
    assert!(!should_enable_ungrouped_drop_target(false, false));
    assert!(!should_enable_ungrouped_drop_target(false, true));
    assert!(!should_enable_ungrouped_drop_target(true, false));
    assert!(should_enable_ungrouped_drop_target(true, true));
}

/// The Chrome/Edge style uses segmented layouts to keep ungrouped tags in their original positions. It also accurately calculates the possible movement directions of grouped elements relative to adjacent ordinary tags/groupings.
///
/// @author kongweiguang
#[test]
fn interleaved_sections_preserve_ungrouped_positions_and_group_step_bounds() {
    let mut tabs = WorkspaceTabs::new(vec![
        tab("tab-1", "One", None),
        tab("tab-2", "Two", Some("group-a")),
        tab("tab-3", "Three", Some("group-a")),
        tab("tab-4", "Four", None),
        tab("tab-5", "Five", None),
    ]);
    tabs.groups = vec![group("group-a", "A", 0)];

    assert_eq!(
        tabs.grouped_indices(),
        vec![
            (None, vec![0]),
            (Some("group-a".to_owned()), vec![1, 2]),
            (None, vec![3, 4]),
        ]
    );
    assert_eq!(tabs.can_move_group_step("group-a"), (true, true));

    let mut leading_group_tabs = WorkspaceTabs::new(vec![
        tab("tab-1", "One", Some("group-a")),
        tab("tab-2", "Two", None),
    ]);
    leading_group_tabs.groups = vec![group("group-a", "A", 0)];
    assert_eq!(
        leading_group_tabs.can_move_group_step("group-a"),
        (false, true)
    );
}

/// Custom hexadecimal colors maintain consistent precision in both UI color value representation and HSLA color conversion processes.
///
/// @author kongweiguang
#[test]
fn custom_group_color_tint_and_hex_conversion_roundtrip() {
    let color =
        kerminal_application::workspace::WorkspaceTabGroupColor::parse_custom_hex("#22C55E")
            .expect("valid hex color");
    let expected: gpui_kit::Hsla = gpui_kit::rgb(0x22c55e).into();
    assert_eq!(hsla_to_custom_hex(expected), "#22c55e");
    assert_eq!(color.custom_rgb(), Some(0x22c55e));
}

/// Tail-end placement focuses on placing tags at the end of the URL, to prevent the synthetic workbench from becoming a potential target for persistent attacks.
///
/// @author kongweiguang
#[test]
fn trailing_drop_appends_atomically_and_ignores_stale_or_already_last_sources() {
    let source_id = TabId::parse("tab-a").expect("valid tab ID");
    let grouped_projection = vec![tab("tab-a", "A", Some("group-a")), tab("tab-b", "B", None)];
    assert_eq!(
        trailing_tab_drop_event(&source_id, &grouped_projection),
        Some(WorkspaceTabEvent::MoveToUngroupedEnd(source_id.clone()))
    );

    let ungrouped_projection = vec![tab("tab-a", "A", None), tab("tab-b", "B", None)];
    assert_eq!(
        trailing_tab_drop_event(&source_id, &ungrouped_projection),
        Some(WorkspaceTabEvent::MoveToUngroupedEnd(source_id.clone()))
    );
    assert_eq!(
        trailing_tab_drop_event(
            &TabId::parse("tab-b").expect("valid tab ID"),
            &ungrouped_projection,
        ),
        None,
        "already-last source has no visible reorder to commit"
    );

    let workbench_id = TabId::parse("sftp-workbench").expect("valid tab ID");
    let mut projection_with_workbench = vec![tab("tab-a", "A", None)];
    assert!(append_shared_sftp_workbench_projection(
        &mut projection_with_workbench,
        &workbench_id,
        false,
    ));
    let tail_event = trailing_tab_drop_event(&source_id, &projection_with_workbench)
        .expect("persistent tab can be dropped after the synthetic workbench projection");
    assert_eq!(
        tail_event,
        WorkspaceTabEvent::MoveToUngroupedEnd(source_id.clone())
    );
    assert!(
        !workspace_tab_event_targets(&tail_event, &workbench_id),
        "the synthetic workbench must not become a persistent drop target"
    );

    assert_eq!(
        trailing_tab_drop_event(
            &TabId::parse("tab-stale").expect("valid tab ID"),
            &ungrouped_projection,
        ),
        None,
        "stale drag identity is ignored before it reaches the reducer"
    );
}

/// When there are multiple groups or tags with varying widths, the scrolling track still includes a 72px drop zone at the end of the width measurement. This ensures that the target doesn’t fall into an overflow state where scrolling isn’t possible.
///
/// @author kongweiguang
#[test]
fn wide_workspace_track_budget_keeps_trailing_ungrouped_target_scrollable() {
    let visible_sections = [
        WorkspaceTabTrackSection {
            header_text_units: Some(5),
            collapsed_header: false,
            visible_tab_count: 3,
            is_ungrouped_drop_target: false,
        },
        WorkspaceTabTrackSection {
            header_text_units: Some(4),
            collapsed_header: false,
            visible_tab_count: 2,
            is_ungrouped_drop_target: false,
        },
        WorkspaceTabTrackSection {
            header_text_units: Some(3),
            collapsed_header: false,
            visible_tab_count: 0,
            is_ungrouped_drop_target: true,
        },
    ];
    let mut without_target = visible_sections;
    without_target[2].is_ungrouped_drop_target = false;

    let content_width = workspace_tab_track_width_budget(&without_target);
    let track_width = workspace_tab_track_width_budget(&visible_sections);

    assert!(content_width > 1_000.);
    assert_eq!(track_width, 1_399.);
    assert_eq!(track_width, content_width + 72.);
}

/// In the normal state, multi-group fixed-width tags also use the full track budget, ensuring that content does not overflow and go beyond the scroll range defined by ScrollHandle.
///
/// @author kongweiguang
#[test]
fn wide_workspace_track_budget_keeps_normal_tabs_scrollable_without_drop_target() {
    let sections = [
        WorkspaceTabTrackSection {
            header_text_units: Some(5),
            collapsed_header: false,
            visible_tab_count: 3,
            is_ungrouped_drop_target: false,
        },
        WorkspaceTabTrackSection {
            header_text_units: Some(4),
            collapsed_header: false,
            visible_tab_count: 2,
            is_ungrouped_drop_target: false,
        },
    ];

    let track_width = workspace_tab_track_width_budget(&sections);

    assert_eq!(track_width, 1_203.);
}

/// The serial numbers follow the global projection index, and do not need to be rearranged due to changes in tag groups or scrolling windows.
#[test]
fn tab_numbers_follow_global_projection_order() {
    let mut tabs = WorkspaceTabs::new(vec![
        tab("tab-a", "A", Some("group-b")),
        tab("tab-b", "B", None),
        tab("tab-c", "C", Some("group-b")),
    ]);
    tabs.show_tab_numbers = true;

    assert_eq!(tabs.display_title(0).to_string(), "1  A");
    assert_eq!(tabs.display_title(1).to_string(), "2  B");
    assert_eq!(tabs.display_title(2).to_string(), "3  C");
}

/// The projection retains the empty groups left over from the external historical files, so that they can be easily identified and cleaned up. However, it no longer combines those empty `(None, [])` pseudo-group segments together.
///
/// @author kongweiguang
#[test]
fn grouped_projection_keeps_empty_groups_without_synthetic_empty_ungrouped() {
    let mut tabs = WorkspaceTabs::new(vec![tab("tab-a", "A", Some("group-b"))]);
    tabs.groups = vec![
        group("group-b", "Operations", 0),
        group("group-empty", "Empty", 1),
    ];

    assert_eq!(
        tabs.grouped_indices(),
        vec![
            (Some("group-b".to_owned()), vec![0]),
            (Some("group-empty".to_owned()), vec![]),
        ]
    );
}

/// Only standardized names are accepted for submission. Blank characters, control characters, and duplicate entries regardless of case are rejected before they can be processed.
#[test]
fn new_group_name_is_trimmed_and_validated() {
    let groups = vec![group("group-a", "DevOps", 0)];

    assert_eq!(
        validate_group_title("  远程主机组  ", &groups, None),
        Ok("远程主机组".to_owned())
    );
    assert_eq!(
        validate_group_title("   ", &groups, None),
        Err(GroupTitleError::Empty)
    );
    assert_eq!(
        validate_group_title("bad\nname", &groups, None),
        Err(GroupTitleError::ControlCharacter)
    );
    assert_eq!(
        validate_group_title("devops", &groups, None),
        Err(GroupTitleError::Duplicate)
    );
    assert_eq!(
        validate_group_title("DevOps", &groups, Some("group-a")),
        Ok("DevOps".to_owned()),
        "renaming a group without changing its name must not collide with itself"
    );
}

/// The renaming process retains the TabId captured when the menu was opened, and will not re-position the user based on any subsequent changes to the activity label.
///
/// @author kongweiguang
#[test]
fn rename_event_keeps_the_captured_tab_identity() {
    let captured_tab = TabId::parse("tab-a").unwrap();
    let event = workspace_name_edit_event(
        WorkspaceNameEditTarget::RenameTab {
            tab_id: captured_tab.clone(),
        },
        "Renamed tab".to_owned(),
    );

    assert_eq!(
        event,
        WorkspaceTabEvent::RenameTab {
            tab_id: captured_tab,
            title: "Renamed tab".to_owned(),
        }
    );
}

/// The drag-and-drop operation retains both the source and target TabIds, allowing the reducer to avoid relying on potentially expired projection indexes.
///
/// @author kongweiguang
#[test]
fn drop_event_keeps_both_captured_tab_identities() {
    let source_tab_id = TabId::parse("tab-source").unwrap();
    let target_tab_id = TabId::parse("tab-target").unwrap();

    assert_eq!(
        tab_drop_event(
            source_tab_id.clone(),
            target_tab_id.clone(),
            TabDropPlacement::After,
        ),
        WorkspaceTabEvent::DropOnTab {
            tab_id: source_tab_id,
            target_tab_id,
            placement: TabDropPlacement::After,
        }
    );
}

/// The decision regarding where to perform the drag-and-drop operation is based on the actual left or right half of the target area. The boundaries are categorized into the right half to ensure consistency and reproducibility of the drop points.
///
/// @author kongweiguang
#[test]
fn tab_drop_placement_uses_target_half() {
    let target_bounds = Bounds {
        origin: point(px(100.), px(0.)),
        size: size(px(180.), px(36.)),
    };

    assert_eq!(
        tab_drop_placement(point(px(189.), px(18.)), target_bounds),
        TabDropPlacement::Before
    );
    assert_eq!(
        tab_drop_placement(point(px(190.), px(18.)), target_bounds),
        TabDropPlacement::After
    );
}

/// Drag the selected head to another head in the same group. The target member will be directly assigned to that position, ensuring accurate placement without any accidental assignments or assignments to empty positions.
///
/// @author kongweiguang
#[test]
fn group_header_drop_targets_first_or_last_member_and_ignores_self_or_empty() {
    let first = TabId::parse("tab-b1").unwrap();
    let last = TabId::parse("tab-b2").unwrap();

    assert_eq!(
        group_header_drop_event(
            "group-a",
            "group-b",
            Some(&first),
            Some(&last),
            TabDropPlacement::Before,
        ),
        Some(WorkspaceTabEvent::DropGroupOnTab {
            group_id: "group-a".to_owned(),
            target_tab_id: first.clone(),
            placement: TabDropPlacement::Before,
        })
    );
    assert_eq!(
        group_header_drop_event(
            "group-a",
            "group-b",
            Some(&first),
            Some(&last),
            TabDropPlacement::After,
        ),
        Some(WorkspaceTabEvent::DropGroupOnTab {
            group_id: "group-a".to_owned(),
            target_tab_id: last.clone(),
            placement: TabDropPlacement::After,
        })
    );
    assert_eq!(
        group_header_drop_event(
            "group-b",
            "group-b",
            Some(&first),
            Some(&last),
            TabDropPlacement::After,
        ),
        None
    );
    assert_eq!(
        group_header_drop_event(
            "group-a",
            "group-empty",
            None,
            None,
            TabDropPlacement::After
        ),
        None
    );
}

/// The label direction keys allow the focus to move cyclically. The Home/End keys bring the focus to either end of the visible collections. Unknown keys do not affect or modify the focus at all.
///
/// @author kongweiguang
#[test]
fn workspace_tab_keyboard_order_wraps_and_respects_boundaries() {
    let ids = [
        TabId::parse("tab-a").unwrap(),
        TabId::parse("tab-b").unwrap(),
        TabId::parse("tab-c").unwrap(),
    ];

    assert_eq!(
        super::workspace_tab_keyboard_target_index(&ids, &ids[0], "ArrowLeft"),
        Some(2)
    );
    assert_eq!(
        super::workspace_tab_keyboard_target_index(&ids, &ids[2], "right"),
        Some(0)
    );
    assert_eq!(
        super::workspace_tab_keyboard_target_index(&ids, &ids[1], "Home"),
        Some(0)
    );
    assert_eq!(
        super::workspace_tab_keyboard_target_index(&ids, &ids[1], "End"),
        Some(2)
    );
    assert_eq!(
        super::workspace_tab_keyboard_target_index(&ids, &ids[1], "Escape"),
        None
    );
    assert_eq!(
        super::workspace_tab_keyboard_target_index(&[], &ids[0], "right"),
        None
    );
}

/// Dragging causes the scroll to move along the edges, respecting the maximum limits at both ends. Once the mouse leaves the edges, any scrolling actions will cease.
///
/// @author kongweiguang
#[test]
fn tab_drag_edge_scroll_is_clamped_and_stops_outside_edge_zones() {
    let viewport = Bounds {
        origin: point(px(100.), px(0.)),
        size: size(px(300.), px(36.)),
    };

    let left = next_tab_drag_scroll_offset(
        point(px(102.), px(18.)),
        viewport,
        point(px(-40.), px(0.)),
        point(px(120.), px(0.)),
    )
    .expect("left edge moves toward the start");
    assert!(left.x > px(-40.));
    assert_eq!(
        next_tab_drag_scroll_offset(
            point(px(105.), px(18.)),
            viewport,
            point(px(0.), px(0.)),
            point(px(120.), px(0.)),
        ),
        None,
        "the start bound prevents positive offsets"
    );

    let right = next_tab_drag_scroll_offset(
        point(px(398.), px(18.)),
        viewport,
        point(px(-100.), px(0.)),
        point(px(120.), px(0.)),
    )
    .expect("right edge moves toward the end");
    assert!(right.x < px(-100.));
    assert_eq!(
        next_tab_drag_scroll_offset(
            point(px(250.), px(18.)),
            viewport,
            point(px(-40.), px(0.)),
            point(px(120.), px(0.)),
        ),
        None
    );
    assert_eq!(
        next_tab_drag_scroll_offset(
            point(px(398.), px(18.)),
            viewport,
            point(px(-120.), px(0.)),
            point(px(120.), px(0.)),
        ),
        None,
        "the end bound prevents overscroll"
    );
    assert_eq!(
        next_tab_drag_scroll_offset(
            point(px(102.), px(40.)),
            viewport,
            point(px(-40.), px(0.)),
            point(px(120.), px(0.)),
        ),
        None,
        "horizontal proximity outside the viewport must not keep scrolling"
    );
}

/// Vertical lines are retained only between adjacent tags that are not activated or hovered over. Tags that are activated or hovered over will not have vertical lines drawn around them.
///
/// @author kongweiguang
#[test]
fn tab_separator_is_hidden_next_to_active_or_hovered_tabs() {
    let mut left = tab("tab-left", "Left", None);
    let right = tab("tab-right", "Right", None);
    let separator_visible = super::render::should_draw_tab_separator;

    assert!(separator_visible(&left, &right, None));
    assert!(!separator_visible(&left, &right, Some(&left.id)));
    left.active = true;
    assert!(!separator_visible(&left, &right, None));
}

/// Enter to process the IME key and clear the marked range. The parent shortcut key still needs to be used before pressing the key, without canceling the editing.
///
/// @author kongweiguang
#[test]
fn ime_key_uses_pre_action_composition_snapshot() {
    for key in ["Escape", "Enter"] {
        let snapshot = Cell::new(None);
        let live_composing = Cell::new(true);

        capture_workspace_name_edit_key(&snapshot, 7, key, true, live_composing.get());
        // InputState will process combined keys before they trigger any events. After that, reading the real-time state no longer represents the state when the button is not pressed.
        live_composing.set(false);

        assert!(!live_composing.get());
        assert_eq!(
            take_workspace_name_edit_key_action(&snapshot, 7, key),
            None,
            "IME {key} must remain an input action after the marked range is cleared"
        );
        assert!(
            snapshot.get().is_none(),
            "a key decision consumes its snapshot"
        );
    }
}

/// The snapshot created by the shortcut key is only established when the focus is input, and it cannot be saved or canceled across generations.
///
/// @author kongweiguang
#[test]
fn rename_key_snapshot_requires_focus_and_current_generation() {
    let snapshot = Cell::new(None);
    capture_workspace_name_edit_key(&snapshot, 3, "Enter", false, false);
    assert!(
        snapshot.get().is_none(),
        "unfocused input must not capture a shortcut"
    );

    capture_workspace_name_edit_key(&snapshot, 3, "Enter", true, false);
    assert_eq!(
        take_workspace_name_edit_key_action(&snapshot, 4, "Enter"),
        None,
        "an old edit generation must not submit the current editor"
    );

    capture_workspace_name_edit_key(&snapshot, 4, "Enter", true, false);
    assert_eq!(
        take_workspace_name_edit_key_action(&snapshot, 4, "Enter"),
        Some(WorkspaceNameEditKeyAction::Submit)
    );
}

/// Batch deletion only applies to the group/order targets at the moment of the click. Subsequent new tags will not expand the scope of the original operation.
#[test]
fn close_intents_capture_ordered_tab_ids_at_click_time() {
    let mut tabs = WorkspaceTabs::new(vec![
        tab("tab-a", "A", Some("group-a")),
        tab("tab-b", "B", Some("group-a")),
        tab("tab-c", "C", Some("group-b")),
        tab("tab-d", "D", None),
    ]);
    tabs.groups = vec![group("group-b", "B", 1), group("group-a", "A", 0)];

    let group_intent = tabs.close_group_intent("group-a").unwrap();
    let right_intent = tabs
        .close_right_intent(&TabId::parse("tab-a").unwrap())
        .unwrap();
    let others_intent = tabs
        .close_others_intent(&TabId::parse("tab-b").unwrap())
        .unwrap();

    assert_eq!(
        group_intent.tab_ids(),
        &[
            TabId::parse("tab-a").unwrap(),
            TabId::parse("tab-b").unwrap()
        ]
    );
    assert_eq!(
        right_intent.tab_ids(),
        &[
            TabId::parse("tab-b").unwrap(),
            TabId::parse("tab-c").unwrap(),
            TabId::parse("tab-d").unwrap()
        ]
    );
    assert_eq!(
        others_intent.tab_ids(),
        &[
            TabId::parse("tab-a").unwrap(),
            TabId::parse("tab-c").unwrap(),
            TabId::parse("tab-d").unwrap()
        ]
    );

    tabs.projection.push(tab("tab-e", "E", Some("group-a")));
    assert_eq!(
        group_intent.tab_ids(),
        &[
            TabId::parse("tab-a").unwrap(),
            TabId::parse("tab-b").unwrap()
        ],
        "the owned intent remains unchanged if the projection refreshes before confirmation"
    );
}

/// The new menu actions are set to “Keep the entire group” and “Keep the anchors within the group” respectively. The target snapshot will not be updated as the projection expands.
///
/// @author kongweiguang
#[test]
fn group_scoped_close_intents_capture_keep_members_and_exact_targets() {
    let mut tabs = WorkspaceTabs::new(vec![
        tab("tab-a", "A", Some("group-a")),
        tab("tab-b", "B", Some("group-a")),
        tab("tab-c", "C", Some("group-b")),
        tab("tab-d", "D", None),
    ]);
    tabs.groups = vec![group("group-a", "A", 0), group("group-b", "B", 1)];

    let close_group_others = tabs
        .close_group_others_intent(&TabId::parse("tab-b").unwrap())
        .unwrap();
    let close_outside = tabs.close_outside_group_intent("group-a").unwrap();

    assert_eq!(
        close_group_others,
        super::WorkspaceCloseBatchIntent::GroupOthers {
            group_id: "group-a".to_owned(),
            keep_tab_id: TabId::parse("tab-b").unwrap(),
            tab_ids: vec![TabId::parse("tab-a").unwrap()],
        }
    );
    assert_eq!(
        close_outside,
        super::WorkspaceCloseBatchIntent::OutsideGroup {
            group_id: "group-a".to_owned(),
            keep_tab_ids: vec![
                TabId::parse("tab-a").unwrap(),
                TabId::parse("tab-b").unwrap(),
            ],
            tab_ids: vec![
                TabId::parse("tab-c").unwrap(),
                TabId::parse("tab-d").unwrap(),
            ],
        }
    );

    tabs.projection.push(tab("tab-e", "E", Some("group-a")));
    assert_eq!(
        close_outside.tab_ids(),
        &[
            TabId::parse("tab-c").unwrap(),
            TabId::parse("tab-d").unwrap()
        ],
        "the menu intent owns its exact click-time close list"
    );
}

/// Use appropriate tag types to identify targets accurately. Avoid including files or transmission tags that are not related to the closure process in the description.
///
/// @author kongweiguang
fn close_target(id: &str, kind: WorkspaceTabKind) -> WorkspaceTabProjection {
    let mut projection = tab(id, id, None);
    projection.kind = kind;
    projection
}

/// For single-terminal scenarios, no files or internal resources are involved in the rules. Both languages retain a recoverable state in case of failure to close.
///
/// @author kongweiguang
#[test]
fn close_confirmation_single_terminal_uses_short_description() {
    let tabs = WorkspaceTabs::new(vec![close_target("terminal-a", WorkspaceTabKind::Terminal)]);
    let tab_ids = vec![TabId::parse("terminal-a").unwrap()];

    assert_eq!(
        tabs.close_confirmation_description(&tab_ids, 1),
        (
            "将关闭此终端标签。关闭失败时，标签会保留。".to_owned(),
            "This terminal tab will close. If closing fails, the tab will stay open.".to_owned(),
        )
    );
}

/// For pure terminal scenarios, the number of files to be captured during batch confirmation is based on the natural plural form. Instructions related to file protection are not displayed.
///
/// @author kongweiguang
#[test]
fn close_confirmation_terminal_batch_uses_actual_count() {
    let tabs = WorkspaceTabs::new(vec![
        close_target("terminal-a", WorkspaceTabKind::Terminal),
        close_target("terminal-b", WorkspaceTabKind::Terminal),
    ]);
    let tab_ids = vec![
        TabId::parse("terminal-a").unwrap(),
        TabId::parse("terminal-b").unwrap(),
    ];

    assert_eq!(
        tabs.close_confirmation_description(&tab_ids, 2),
        (
            "将关闭 2 个终端标签。关闭失败的标签会保留。".to_owned(),
            "This will close 2 terminal tabs. Tabs that fail to close will stay open.".to_owned(),
        )
    );
}

/// When mixed mode is disabled, only the number of actual files captured will be counted. The total number of files with other labels remains unchanged. Additionally, errors related to bilingual singular and plural forms, as well as those indicating that no save operation was performed, are not displayed.
///
/// @author kongweiguang
#[test]
fn close_confirmation_mixed_targets_count_only_selected_files() {
    let tabs = WorkspaceTabs::new(vec![
        close_target("terminal-a", WorkspaceTabKind::Terminal),
        close_target("terminal-b", WorkspaceTabKind::Terminal),
        close_target("file-a", WorkspaceTabKind::WorkspaceFile),
        close_target("file-b", WorkspaceTabKind::WorkspaceFile),
        close_target("transfer", WorkspaceTabKind::SftpTransfer),
        close_target("future", WorkspaceTabKind::Unsupported("future".into())),
    ]);

    for (ids, terminal_count, zh_description, en_description) in [
        (
            vec!["terminal-a", "file-a", "transfer", "future"],
            1,
            "将关闭 4 个标签，包含 1 个终端和 1 个文件。未保存的文件会另行确认。终端关闭失败时，标签会保留。",
            "This will close 4 tabs, including 1 terminal and 1 file. You'll be prompted about unsaved files. Terminal tabs that fail to close will stay open.",
        ),
        (
            vec![
                "terminal-a",
                "terminal-b",
                "file-a",
                "file-b",
                "transfer",
                "future",
            ],
            2,
            "将关闭 6 个标签，包含 2 个终端和 2 个文件。未保存的文件会另行确认。终端关闭失败时，标签会保留。",
            "This will close 6 tabs, including 2 terminals and 2 files. You'll be prompted about unsaved files. Terminal tabs that fail to close will stay open.",
        ),
    ] {
        let tab_ids = ids
            .into_iter()
            .map(|id| TabId::parse(id).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            tabs.close_confirmation_description(&tab_ids, terminal_count),
            (zh_description.to_owned(), en_description.to_owned())
        );
    }
}

/// Transmissions and files with unknown tags will not trigger the generation of file descriptions. Also, real files that are not selected will not be included in this confirmation process.
///
/// @author kongweiguang
#[test]
fn close_confirmation_non_file_targets_omit_unsaved_file_notice() {
    let tabs = WorkspaceTabs::new(vec![
        close_target("terminal-a", WorkspaceTabKind::Terminal),
        close_target("transfer", WorkspaceTabKind::SftpTransfer),
        close_target("future", WorkspaceTabKind::Unsupported("future".into())),
        close_target("unselected-file", WorkspaceTabKind::WorkspaceFile),
    ]);
    let tab_ids = ["terminal-a", "transfer", "future"]
        .into_iter()
        .map(|id| TabId::parse(id).unwrap())
        .collect::<Vec<_>>();

    assert_eq!(
        tabs.close_confirmation_description(&tab_ids, 1),
        (
            "将关闭 3 个标签，其中 1 个终端。终端关闭失败时，标签会保留。".to_owned(),
            "This will close 3 tabs, including 1 terminal. Terminal tabs that fail to close will stay open."
                .to_owned(),
        )
    );
}

/// The instructions for closing the shared workspace clearly state that the interface should be minimized, to prevent users from assuming that any ongoing transfer tasks will be terminated.
///
/// @author kongweiguang
#[test]
fn close_confirmation_for_shared_workbench_preserves_running_transfers() {
    let tabs = WorkspaceTabs::new(vec![close_target(
        "sftp-workbench",
        WorkspaceTabKind::SftpWorkbench,
    )]);
    let tab_ids = vec![TabId::parse("sftp-workbench").expect("valid tab ID")];

    assert_eq!(
        tabs.close_confirmation_description(&tab_ids, 0),
        (
            "将关闭共享 SFTP 工作台视图，已有传输任务会继续运行。".to_owned(),
            "This closes the shared SFTP workbench view; existing transfers keep running."
                .to_owned(),
        )
    );
}

/// Exercise the production alert callbacks through Base's real Confirm/Cancel actions;
/// callback return values alone cannot detect a second pop or delayed focus restoration.
///
/// @author kongweiguang
mod close_confirmation_gpui {
    use super::*;
    use crate::features::workspace_tabs::{
        WorkspaceTabCloseConfirmationFocusPhase, WorkspaceTabCloseConfirmationPreferenceHook,
    };
    use gpui::component::{
        WindowExt as _,
        dialog::{Cancel, Confirm},
    };
    use gpui::{
        AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
        ParentElement as _, Render, Styled as _, Subscription, TestAppContext, VisualTestContext,
        Window, div,
    };
    use gpui_kit as gpui;
    use std::{cell::RefCell, rc::Rc, time::Duration};

    struct ConfirmationHarness {
        tabs: Entity<WorkspaceTabs>,
        tab_id: TabId,
        before: FocusHandle,
        later: FocusHandle,
        phases: Rc<RefCell<Vec<WorkspaceTabCloseConfirmationFocusPhase>>>,
        events: Rc<RefCell<Vec<WorkspaceTabEvent>>>,
        _event_subscription: Subscription,
    }

    impl ConfirmationHarness {
        /// Keep both focus nodes mounted while observing the real tab event emitter. The fixture
        /// intentionally avoids emulating Root’s asynchronous close mechanism. The fixture
        /// explicitly maintains the order of tags, preventing any inconsistencies in the focus set
        /// caused by incorrect closing procedures during testing.
        ///
        /// @author kongweiguang
        fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
            let tab_id = TabId::new();
            let tabs = cx.new(|_| {
                WorkspaceTabs::new(vec![WorkspaceTabProjection {
                    id: tab_id.clone(),
                    title: "Terminal".into(),
                    group_id: None,
                    active: true,
                    kind: WorkspaceTabKind::Terminal,
                    layout: None,
                }])
            });
            let phases = Rc::new(RefCell::new(Vec::new()));
            let recorded_phases = phases.clone();
            tabs.update(cx, |tabs, _| {
                tabs.close_confirmation_focus_hook = Some(Rc::new(move |phase, _, _, _, _| {
                    recorded_phases.borrow_mut().push(phase);
                }));
            });
            let events = Rc::new(RefCell::new(Vec::new()));
            let recorded_events = events.clone();
            let event_subscription =
                cx.subscribe(&tabs, move |_, _, event: &WorkspaceTabEvent, _| {
                    recorded_events.borrow_mut().push(event.clone());
                });
            let before = cx.focus_handle();
            before.focus(window, cx);
            Self {
                tabs,
                tab_id: tab_id.clone(),
                before,
                later: cx.focus_handle(),
                phases,
                events,
                _event_subscription: event_subscription,
            }
        }
    }

    impl Render for ConfirmationHarness {
        /// A real dispatch tree is necessary: the test must prove that the mounted
        /// dialog consumes Confirm, rather than call the on_ok closure directly.
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(div().size_0().track_focus(&self.before))
                .child(div().size_0().track_focus(&self.later))
        }
    }

    /// Mount the same Kit Root/plugin combination used by gpui_kit::open_window;
    /// reduced entrance motion does not disable Kit's separate 250ms restore task.
    fn fixture(cx: &mut TestAppContext) -> (Entity<ConfirmationHarness>, &mut VisualTestContext) {
        cx.update(|app| {
            gpui::init(app);
            app.set_reduce_motion(true);
        });
        let slot = Rc::new(RefCell::new(None));
        let returned = slot.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let harness = cx.new(|cx| ConfirmationHarness::new(window, cx));
            *returned.borrow_mut() = Some(harness.clone());
            gpui::base::Root::new(harness, window, cx)
        });
        let harness = slot.borrow_mut().take().expect("mounted harness");
        draw_dialog(visual);
        (harness, visual)
    }

    /// Render pending layer changes without advancing the executor's virtual clock,
    /// preserving the race between the immediate handoff and Kit's restore timer.
    fn draw_dialog(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, app| window.draw(app).clear(app));
        cx.update(|window, app| window.draw(app).clear(app));
    }

    /// Open through WorkspaceTabs so the test covers its actual lifecycle hooks
    /// and event callback, including its choice to own or defer dialog dismissal.
    fn open_confirmation(harness: &Entity<ConfirmationHarness>, cx: &mut VisualTestContext) {
        cx.update(|window, app| {
            harness.update(app, |harness, cx| {
                let tab_id = harness.tab_id.clone();
                harness
                    .tabs
                    .update(cx, |tabs, cx| tabs.request_close_tab(tab_id, window, cx));
            });
            assert!(window.has_active_dialog(app));
        });
        draw_dialog(cx);
    }

    /// The formerly failing path restores a newer Root/pane focus at 250ms;
    /// asserting immediately and after that deadline distinguishes both states.
    #[gpui::test]
    fn confirm_emits_once_and_keeps_later_focus_after_animation(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        open_confirmation(&harness, cx);
        cx.dispatch_action(Confirm { secondary: false });
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let later = harness.read_with(app, |harness, _| {
                assert_eq!(
                    *harness.phases.borrow(),
                    vec![
                        WorkspaceTabCloseConfirmationFocusPhase::Requested,
                        WorkspaceTabCloseConfirmationFocusPhase::Confirmed
                    ],
                );
                assert_eq!(
                    *harness.events.borrow(),
                    vec![WorkspaceTabEvent::Close(harness.tab_id.clone())]
                );
                assert_eq!(window.focused(app).as_ref(), Some(&harness.before));
                harness.later.clone()
            });
            window.focus(&later, app);
        });
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        cx.update(|window, app| {
            harness.read_with(app, |harness, _| {
                assert_eq!(window.focused(app).as_ref(), Some(&harness.later));
                assert_eq!(harness.events.borrow().len(), 1);
            });
        });
    }

    /// Cancellation must retain Kit's ordinary synchronous Cancel path and never
    /// publish the resource-close event that only confirmation authorizes.
    #[gpui::test]
    fn cancel_restores_original_focus_without_close_event(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        open_confirmation(&harness, cx);
        cx.dispatch_action(Cancel);
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            harness.read_with(app, |harness, _| {
                assert_eq!(
                    *harness.phases.borrow(),
                    vec![
                        WorkspaceTabCloseConfirmationFocusPhase::Requested,
                        WorkspaceTabCloseConfirmationFocusPhase::Cancelled
                    ],
                );
                assert!(harness.events.borrow().is_empty());
                assert_eq!(window.focused(app).as_ref(), Some(&harness.before));
            });
        });
    }

    /// Returning true after an explicit close would pop the underlying dialog;
    /// its survival proves the confirmation callback owns exactly one dismissal.
    #[gpui::test]
    fn confirm_pops_only_its_own_nested_dialog(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        cx.update(|window, app| {
            window.open_dialog(app, |dialog, _, _| dialog.title("Underlying dialog"));
        });
        draw_dialog(cx);
        let underlying_focus =
            cx.update(|window, app| window.focused(app).expect("underlying focus"));
        open_confirmation(&harness, cx);
        cx.dispatch_action(Confirm { secondary: false });
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(
                window.has_active_dialog(app),
                "the underlying dialog must not be popped"
            );
            assert_eq!(window.focused(app).as_ref(), Some(&underlying_focus));
            harness.read_with(app, |harness, _| {
                assert_eq!(harness.events.borrow().len(), 1)
            });
            window.close_dialog(app);
            assert!(
                !window.has_active_dialog(app),
                "only the underlying dialog remained"
            );
            harness.read_with(app, |harness, _| {
                assert_eq!(window.focused(app).as_ref(), Some(&harness.before));
            });
        });
    }

    /// When the popover is directly closed from the outside, the confirmation button for closing the gate should not be permanently locked. If the closure is requested again, it must be self-repaired, and the old focus ticket must be revoked.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn external_dialog_close_self_heals_stale_latch_and_cancels_focus(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        open_confirmation(&harness, cx);
        cx.update(|window, app| {
            window.close_dialog(app);
            assert!(!window.has_active_dialog(app));
        });
        draw_dialog(cx);

        open_confirmation(&harness, cx);
        cx.dispatch_action(Confirm { secondary: false });
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            harness.read_with(app, |harness, _| {
                assert_eq!(
                    *harness.phases.borrow(),
                    vec![
                        WorkspaceTabCloseConfirmationFocusPhase::Requested,
                        WorkspaceTabCloseConfirmationFocusPhase::Cancelled,
                        WorkspaceTabCloseConfirmationFocusPhase::Requested,
                        WorkspaceTabCloseConfirmationFocusPhase::Confirmed,
                    ],
                );
                assert_eq!(
                    *harness.events.borrow(),
                    vec![WorkspaceTabEvent::Close(harness.tab_id.clone())]
                );
            });
        });
    }

    /// After checking the box “Do not prompt again when closing”, you can avoid seeing those confirmation pop-ups by using the preference option. Once this is done, no more pop-ups will appear.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn dont_ask_again_checked_and_confirmed_disables_future_prompts(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        let disable_calls = Rc::new(Cell::new(0usize));
        let disable_calls_for_hook = disable_calls.clone();
        let tabs_for_hook = cx.update(|_, app| harness.read(app).tabs.clone());
        cx.update(|_, app| {
            tabs_for_hook.update(app, |tabs, cx| {
                let tabs_weak = tabs_for_hook.downgrade();
                tabs.set_close_confirmation_preference_hook(
                    Some(WorkspaceTabCloseConfirmationPreferenceHook {
                        can_disable: Rc::new(|_| true),
                        disable: Rc::new(move |app| {
                            disable_calls_for_hook.set(disable_calls_for_hook.get() + 1);
                            if let Some(tabs) = tabs_weak.upgrade() {
                                tabs.update(app, |tabs, cx| {
                                    tabs.set_confirm_terminal_close(false, cx);
                                });
                            }
                        }),
                    }),
                    cx,
                );
            });
        });

        open_confirmation(&harness, cx);
        let checkbox_center = cx.update(|window, _| {
            let checkbox_id: gpui::ElementId = "workspace-tab-close-dont-ask-again".into();
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.visible() && node.path().last() == Some(&checkbox_id))
                .expect("dont-ask-again checkbox must render when preferences are editable")
                .bounds()
                .center()
        });
        cx.simulate_click(checkbox_center, gpui::Modifiers::none());
        draw_dialog(cx);

        cx.dispatch_action(Confirm { secondary: false });
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            assert_eq!(disable_calls.get(), 1);
            harness.read_with(app, |harness, _| {
                assert_eq!(harness.events.borrow().len(), 1);
            });
        });

        // Once the preference takes effect, closing the terminal tab will directly trigger the closure event, without any confirmation dialog box appearing.
        cx.update(|window, app| {
            let (tabs, tab_id) = harness.read_with(app, |harness, _| {
                (harness.tabs.clone(), harness.tab_id.clone())
            });
            tabs.update(app, |tabs, cx| tabs.request_close_tab(tab_id, window, cx));
            assert!(!window.has_active_dialog(app));
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            harness.read_with(app, |harness, _| {
                assert_eq!(harness.events.borrow().len(), 2);
            });
        });
    }

    /// Select “Do not prompt again when closing”, but if you cancel the closing process, you cannot persist to disk to modify settings, nor can you close the tag.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn dont_ask_again_checked_and_cancelled_keeps_confirmation_enabled(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        let disable_calls = Rc::new(Cell::new(0usize));
        let disable_calls_for_hook = disable_calls.clone();
        cx.update(|_, app| {
            let tabs = harness.read(app).tabs.clone();
            tabs.update(app, |tabs, cx| {
                tabs.set_close_confirmation_preference_hook(
                    Some(WorkspaceTabCloseConfirmationPreferenceHook {
                        can_disable: Rc::new(|_| true),
                        disable: Rc::new(move |_| {
                            disable_calls_for_hook.set(disable_calls_for_hook.get() + 1);
                        }),
                    }),
                    cx,
                );
            });
        });

        open_confirmation(&harness, cx);
        let checkbox_center = cx.update(|window, _| {
            let checkbox_id: gpui::ElementId = "workspace-tab-close-dont-ask-again".into();
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.visible() && node.path().last() == Some(&checkbox_id))
                .expect("dont-ask-again checkbox must render")
                .bounds()
                .center()
        });
        cx.simulate_click(checkbox_center, gpui::Modifiers::none());
        draw_dialog(cx);

        cx.dispatch_action(Cancel);
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            assert_eq!(disable_calls.get(), 0);
            harness.read_with(app, |harness, _| {
                assert!(harness.events.borrow().is_empty());
            });
        });

        // The pop-up window still appears when the application is closed next time, and the default setting is to keep it enabled.
        open_confirmation(&harness, cx);
        cx.dispatch_action(Confirm { secondary: false });
        cx.run_until_parked();
        assert_eq!(disable_calls.get(), 0);
    }

    /// In read-only or conflicting lock states, the “Displays a checkbox indicating that notifications will not be shown when the application is closed” option cannot be displayed.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn locked_preferences_hides_dont_ask_again_checkbox(cx: &mut TestAppContext) {
        let (harness, cx) = fixture(cx);
        cx.update(|_, app| {
            let tabs = harness.read(app).tabs.clone();
            tabs.update(app, |tabs, cx| {
                tabs.set_close_confirmation_preference_hook(
                    Some(WorkspaceTabCloseConfirmationPreferenceHook {
                        can_disable: Rc::new(|_| false),
                        disable: Rc::new(|_| {}),
                    }),
                    cx,
                );
            });
        });

        open_confirmation(&harness, cx);
        let has_checkbox = cx.update(|window, _| {
            let checkbox_id: gpui::ElementId = "workspace-tab-close-dont-ask-again".into();
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .any(|node| node.visible() && node.path().last() == Some(&checkbox_id))
        });
        assert!(!has_checkbox);
        cx.dispatch_action(Cancel);
        cx.run_until_parked();
    }
}

/// Render the production tab chrome and dispatch a real hit inside the measured tab box.
///
/// @author kongweiguang
mod workspace_tabs_gpui_chrome {
    use super::*;
    use gpui::{
        AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, Modifiers,
        ParentElement as _, Render, Styled as _, Subscription, TestAppContext, VisualTestContext,
        Window, div, point, size,
    };
    use gpui_kit as gpui;
    use std::{cell::RefCell, rc::Rc};

    struct ChromeHarness {
        tabs: Entity<WorkspaceTabs>,
        events: Rc<RefCell<Vec<WorkspaceTabEvent>>>,
        create_events: Rc<RefCell<Vec<WorkspaceTabsCreateEvent>>>,
        tab_ids: Vec<TabId>,
        _event_subscription: Subscription,
        _create_event_subscription: Subscription,
    }

    impl ChromeHarness {
        /// Build multiple stable test tabs so keyboard navigation exercises real horizontal overflow.
        ///
        /// @author kongweiguang
        fn with_tab_count(cx: &mut Context<Self>, count: usize) -> Self {
            let tab_ids = (0..count)
                .map(|index| {
                    let id = match index {
                        0 => "tab-chrome-first".to_owned(),
                        1 => "tab-chrome-second".to_owned(),
                        _ => format!("tab-chrome-overflow-{index}"),
                    };
                    TabId::parse(&id).expect("valid test tab ID")
                })
                .collect::<Vec<_>>();
            let projection = tab_ids
                .iter()
                .enumerate()
                .map(|(index, id)| WorkspaceTabProjection {
                    id: id.clone(),
                    title: match index {
                        0 => "Selected terminal".into(),
                        1 => "Target terminal".into(),
                        _ => format!("Overflow terminal {index}").into(),
                    },
                    group_id: None,
                    active: index == 0,
                    kind: WorkspaceTabKind::Terminal,
                    layout: None,
                })
                .collect();
            let tabs = cx.new(|_| WorkspaceTabs::new(projection));
            let events = Rc::new(RefCell::new(Vec::new()));
            let recorded_events = events.clone();
            let event_subscription =
                cx.subscribe(&tabs, move |_, _, event: &WorkspaceTabEvent, _| {
                    recorded_events.borrow_mut().push(event.clone());
                });
            let create_events = Rc::new(RefCell::new(Vec::new()));
            let recorded_create_events = create_events.clone();
            let create_event_subscription =
                cx.subscribe(&tabs, move |_, _, event: &WorkspaceTabsCreateEvent, _| {
                    recorded_create_events.borrow_mut().push(event.clone());
                });
            Self {
                tabs,
                events,
                create_events,
                tab_ids,
                _event_subscription: event_subscription,
                _create_event_subscription: create_event_subscription,
            }
        }
    }

    impl Render for ChromeHarness {
        /// The actual WorkspaceTabs entity is mounted so element hitboxes and click bubbling are exercised.
        /// Harness mirrors the workbench title bar's shared 4px leading inset.
        ///
        /// @author kongweiguang
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("workspace-tabs-chrome-harness")
                .debug_selector(|| "workspace-tabs-chrome-harness".to_owned())
                .size_full()
                .pl_1()
                .child(self.tabs.clone())
        }
    }

    /// Mount a real GPUI dispatch tree with the ordinary two-tab projection.
    ///
    /// @author kongweiguang
    fn fixture(cx: &mut TestAppContext) -> (Entity<ChromeHarness>, &mut VisualTestContext) {
        fixture_with_tab_count(cx, 2)
    }

    /// Mount the production tab view with a caller-selected count for real overflow and focus tests.
    ///
    /// @author kongweiguang
    fn fixture_with_tab_count(
        cx: &mut TestAppContext,
        count: usize,
    ) -> (Entity<ChromeHarness>, &mut VisualTestContext) {
        cx.update(|app| {
            gpui::init(app);
            app.set_reduce_motion(true);
        });
        let slot = Rc::new(RefCell::new(None));
        let returned = slot.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let harness = cx.new(|cx| ChromeHarness::with_tab_count(cx, count));
            *returned.borrow_mut() = Some(harness.clone());
            gpui::base::Root::new(harness, window, cx)
        });
        let harness = slot.borrow_mut().take().expect("mounted chrome harness");
        draw(visual);
        (harness, visual)
    }

    /// The drawing occurs after the dispatch, so the actual bounds of the next frame and the
    /// scheduled minimum reveal time coincide. The test window doesn’t involve any platform frame
    /// cycles, so only two explicit rendering callbacks for GPUI frames are executed, with tasks
    /// being cleared between these two frames. A fixed upper limit is used to prevent unbounded
    /// frame supplementation from masking missed scheduling on the production side.
    ///
    /// @author kongweiguang
    fn draw(visual: &mut VisualTestContext) {
        visual.run_until_parked();
        visual.update(|window, app| {
            window.draw(app).clear(app);
            window.simulate_next_frame(app);
        });
        visual.run_until_parked();
        visual.update(|window, app| {
            window.draw(app).clear(app);
            window.simulate_next_frame(app);
        });
        visual.run_until_parked();
    }

    /// Closing the layout three times will make the list entry disappear. Reopening the file tab
    /// will restore the entry. It is necessary to measure against the final viewport and ensure
    /// that the close button is accessible. Scaling by 150% uses the actual GPUI layout, avoiding
    /// regression based solely on fixed-width arithmetic calculations.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn reopened_file_tab_reveals_after_picker_appears_at_fractional_scale(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 6);
        visual.simulate_scale_factor_change(1.5);
        visual.simulate_resize(size(px(600.), px(160.)));
        draw(visual);
        let tabs = visual.update(|_, app| harness.read(app).tabs.clone());
        let original = visual.update(|_, app| tabs.read(app).projection.clone());
        for length in (3..6).rev() {
            visual.update(|_, app| {
                tabs.update(app, |tabs, cx| {
                    let mut next = tabs.projection.clone();
                    next.truncate(length);
                    tabs.set_projection(next, cx);
                });
            });
            draw(visual);
        }
        assert!(!visual.update(|_, app| tabs.read(app).show_tab_picker));

        let mut reopened = original[3].clone();
        reopened.kind = WorkspaceTabKind::WorkspaceFile;
        reopened.active = true;
        let reopened_id = reopened.id.clone();
        visual.update(|_, app| {
            tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                for tab in &mut next {
                    tab.active = false;
                }
                next.push(reopened);
                tabs.set_projection(next, cx);
            });
        });
        draw(visual);
        draw(visual);

        let close_selector = format!("workspace-tab-close-{}", reopened_id.as_str());
        let tab_selector = format!("workspace-tab-hitbox-{}", reopened_id.as_str());
        let (viewport, tab_bounds, close_bounds, picker, pending, offset) =
            visual.update(|window, app| {
                let tabs = tabs.read(app);
                (
                    tabs.scroll_handle.bounds(),
                    window.debug_selector_bounds(&tab_selector).unwrap(),
                    window.debug_selector_bounds(&close_selector).unwrap(),
                    tabs.show_tab_picker,
                    tabs.pending_tab_reveal.is_some(),
                    tabs.scroll_handle.offset(),
                )
            });
        assert!(picker, "reopening must cause the real picker to appear");
        assert!(!pending, "the settled reveal must be consumed");
        assert!(
            tab_bounds.left() >= viewport.left() && tab_bounds.right() <= viewport.right(),
            "active tab must fit the final viewport: tab={tab_bounds:?}, viewport={viewport:?}, offset={offset:?}"
        );
        assert!(close_bounds.left() >= viewport.left() && close_bounds.right() <= viewport.right());
        visual.simulate_click(close_bounds.center(), Modifiers::default());
        draw(visual);
        assert!(visual.update(|_, app| {
            harness
                .read(app)
                .events
                .borrow()
                .contains(&WorkspaceTabEvent::Close(reopened_id))
        }));
    }

    /// When the content is shortened enough to trigger automatic clamping by GPUI, the new requests for the active tag should still be directed to the correct target, rather than being misinterpreted as manual scrolling.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn active_tab_reveal_survives_automatic_scroll_clamp(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 8);
        visual.simulate_scale_factor_change(1.5);
        visual.simulate_resize(size(px(600.), px(160.)));
        draw(visual);
        let tabs = visual.update(|_, app| harness.read(app).tabs.clone());
        visual.update(|_, app| {
            tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                for tab in &mut next {
                    tab.active = false;
                }
                next.last_mut().unwrap().active = true;
                tabs.set_projection(next, cx);
            });
        });
        draw(visual);
        draw(visual);
        let previous_offset = visual.update(|_, app| tabs.read(app).scroll_handle.offset());
        assert!(
            previous_offset.x < px(-400.),
            "fixture must begin near the end"
        );

        visual.update(|_, app| {
            tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                next.truncate(5);
                next[0].active = true;
                tabs.set_projection(next, cx);
            });
        });
        draw(visual);
        draw(visual);
        let (viewport, first, offset) = visual.update(|window, app| {
            let tabs = tabs.read(app);
            (
                tabs.scroll_handle.bounds(),
                window
                    .debug_selector_bounds("workspace-tab-hitbox-tab-chrome-first")
                    .unwrap(),
                tabs.scroll_handle.offset(),
            )
        });
        assert!(
            first.left() >= viewport.left() && first.right() <= viewport.right(),
            "automatic clamp must not discard the active reveal: tab={first:?}, viewport={viewport:?}, before={previous_offset:?}, after={offset:?}"
        );
    }

    /// If the user changes the offset before the next frame arrives after the new selection is made, the old automatic positioning mechanism will not be able to overwrite the manually set position.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn manual_scroll_after_selection_cancels_pending_reveal(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 8);
        visual.simulate_resize(size(px(600.), px(160.)));
        draw(visual);
        let tabs = visual.update(|_, app| harness.read(app).tabs.clone());
        visual.update(|_, app| {
            tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                next[0].active = false;
                next.last_mut().unwrap().active = true;
                tabs.set_projection(next, cx);
                tabs.scroll_handle.set_offset(point(px(-40.), px(0.)));
            });
        });
        draw(visual);
        draw(visual);
        let (offset, pending) = visual.update(|_, app| {
            let tabs = tabs.read(app);
            (
                tabs.scroll_handle.offset(),
                tabs.pending_tab_reveal.is_some(),
            )
        });
        assert_eq!(offset, point(px(-40.), px(0.)));
        assert!(!pending, "manual scrolling supersedes the pending reveal");
    }

    /// The real scroll event directly cancels the unexecuted automatic positioning, preventing subsequent layout changes from misinterpreting user intentions.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn wheel_input_supersedes_pending_active_tab_reveal(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 8);
        visual.simulate_resize(size(px(600.), px(160.)));
        draw(visual);
        let tabs = visual.update(|_, app| harness.read(app).tabs.clone());
        let viewport = visual.update(|_, app| tabs.read(app).scroll_handle.bounds());
        visual.update(|_, app| {
            tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                next[0].active = false;
                next.last_mut().unwrap().active = true;
                tabs.set_projection(next, cx);
                assert!(tabs.pending_tab_reveal.is_some());
            });
        });
        visual.simulate_event(gpui::ScrollEvent {
            position: viewport.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(-40.), px(0.))),
            modifiers: Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        assert!(!visual.update(|_, app| tabs.read(app).pending_tab_reveal.is_some()));
        draw(visual);
        draw(visual);
        assert_eq!(
            visual.update(|_, app| tabs.read(app).scroll_handle.offset()),
            point(px(-40.), px(0.))
        );
    }

    /// The delay measurement from the previous frame cannot be used for the subsequent generation. The new target still appears according to its actual boundaries.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn stale_tab_reveal_callback_preserves_new_selection(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 8);
        visual.simulate_resize(size(px(600.), px(160.)));
        draw(visual);
        let tabs = visual.update(|_, app| harness.read(app).tabs.clone());
        let target = visual.update(|window, app| {
            tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                next[0].active = false;
                next[7].active = true;
                tabs.set_projection(next, cx);
            });
            window.draw(app).clear(app);
            let target = tabs.update(app, |tabs, cx| {
                let mut next = tabs.projection.clone();
                next[7].active = false;
                next[4].active = true;
                let target = next[4].id.clone();
                tabs.set_projection(next, cx);
                target
            });
            assert!(window.simulate_next_frame(app) > 0);
            assert_eq!(
                tabs.read(app)
                    .pending_tab_reveal
                    .as_ref()
                    .map(|pending| pending.tab_id.clone()),
                Some(target.clone())
            );
            target
        });
        draw(visual);
        draw(visual);
        let selector = format!("workspace-tab-hitbox-{}", target.as_str());
        let (viewport, target_bounds) = visual.update(|window, app| {
            (
                tabs.read(app).scroll_handle.bounds(),
                window.debug_selector_bounds(&selector).unwrap(),
            )
        });
        assert!(target_bounds.left() >= viewport.left());
        assert!(target_bounds.right() <= viewport.right());
    }

    /// The folded group will not mount active tags; this target cannot permanently retain positioning requests due to the absence of bounds.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn collapsed_active_tab_does_not_keep_unmeasurable_reveal(cx: &mut TestAppContext) {
        let (harness, visual) = fixture(cx);
        let tabs = visual.update(|_, app| harness.read(app).tabs.clone());
        visual.update(|_, app| {
            tabs.update(app, |tabs, cx| {
                let mut collapsed = group("collapsed", "Collapsed", 0);
                collapsed.collapsed = true;
                tabs.set_groups(vec![collapsed], cx);
                let mut next = tabs.projection.clone();
                next[0].active = false;
                next[1].active = true;
                next[1].group_id = Some("collapsed".into());
                tabs.set_projection(next, cx);
            });
        });
        draw(visual);
        assert!(!visual.update(|_, app| tabs.read(app).pending_tab_reveal.is_some()));
    }

    /// The Home/End button now shifts the focus to the selected tabs, making them visible within
    /// their designated boundaries, even when the Home button is pressed while the tab is already
    /// focused. Modified chord combinations are not processed yet; therefore, the Alt+Space
    /// combination is used to navigate between windows. A total of 12 test tabs are used, each
    /// corresponding to a static selector, thereby satisfying the static lifecycle requirements of
    /// GPUI testing.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn keyboard_home_end_reveal_focused_tabs_inside_overflow_viewport(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 12);
        visual.simulate_resize(size(px(480.), px(160.)));
        draw(visual);

        let (first_tab_id, last_tab_id) = visual.update(|_, app| {
            harness.read_with(app, |harness, _| {
                (
                    harness.tab_ids.first().expect("first tab").clone(),
                    harness.tab_ids.last().expect("last tab").clone(),
                )
            })
        });
        const FIRST_SELECTOR: &str = "workspace-tab-hitbox-tab-chrome-first";
        const LAST_SELECTOR: &str = "workspace-tab-hitbox-tab-chrome-overflow-11";
        let viewport_before = visual.update(|_, app| {
            harness.read_with(app, |harness, app| {
                harness
                    .tabs
                    .read_with(app, |tabs, _| tabs.scroll_handle.bounds())
            })
        });
        let first_before = visual
            .debug_bounds(FIRST_SELECTOR)
            .expect("first tab is measured");
        let last_before = visual
            .debug_bounds(LAST_SELECTOR)
            .expect("last tab is measured before scrolling");
        assert!(
            last_before.right() > viewport_before.right(),
            "fixture must begin with the final tab clipped by real horizontal overflow"
        );

        visual.simulate_click(
            point(
                first_before.origin.x + first_before.size.width / 2.,
                first_before.origin.y + first_before.size.height / 2.,
            ),
            Modifiers::default(),
        );
        draw(visual);
        visual.update(|_, app| {
            harness.update(app, |harness, _| harness.events.borrow_mut().clear());
        });

        visual.simulate_keystrokes("end");
        draw(visual);
        let viewport_at_end = visual.update(|_, app| {
            harness.read_with(app, |harness, app| {
                harness
                    .tabs
                    .read_with(app, |tabs, _| tabs.scroll_handle.bounds())
            })
        });
        let last_at_end = visual
            .debug_bounds(LAST_SELECTOR)
            .expect("last tab remains mounted after End");
        let end_reveal_diagnostics = visual.update(|window, app| {
            harness.read_with(app, |harness, app| {
                harness.tabs.read_with(app, |tabs, _| {
                    (
                        tabs.scroll_handle.offset(),
                        tabs.scroll_handle.max_offset(),
                        tabs.roving_focus_tab_id.clone(),
                        tabs.tab_focus_handles
                            .get(&last_tab_id)
                            .is_some_and(|focus| focus.is_focused(window)),
                        tabs.pending_tab_reveal.as_ref().map(|pending| {
                            (
                                pending.tab_id.clone(),
                                pending.generation,
                                pending.expected_offset,
                                pending.reason,
                            )
                        }),
                    )
                })
            })
        });
        assert!(
            end_reveal_diagnostics.4.is_none(),
            "the scheduled End reveal must be consumed by a delivered GPUI frame: target={last_tab_id:?}, pending={:?}",
            end_reveal_diagnostics.4
        );
        assert!(
            last_at_end.left() >= viewport_at_end.left()
                && last_at_end.right() <= viewport_at_end.right(),
            "End must reveal the focused tab completely within the viewport: target={last_tab_id:?}, measured={last_at_end:?}, viewport={viewport_at_end:?}, offset={:?}, max_offset={:?}, roving_focus={:?}, target_focused={}, pending={:?}",
            end_reveal_diagnostics.0,
            end_reveal_diagnostics.1,
            end_reveal_diagnostics.2,
            end_reveal_diagnostics.3,
            end_reveal_diagnostics.4
        );
        let end_focus_is_current = visual.update(|window, app| {
            harness.read_with(app, |harness, app| {
                harness.tabs.read_with(app, |tabs, _| {
                    tabs.roving_focus_tab_id.as_ref() == Some(&last_tab_id)
                        && tabs
                            .tab_focus_handles
                            .get(&last_tab_id)
                            .is_some_and(|focus| focus.is_focused(window))
                })
            })
        });
        assert!(end_focus_is_current, "End must focus the final visible tab");
        let events_after_end = visual
            .update(|_, app| harness.read_with(app, |harness, _| harness.events.borrow().clone()));
        assert!(
            events_after_end.is_empty(),
            "roving focus does not activate the tab"
        );

        visual.simulate_keystrokes("home");
        draw(visual);
        let viewport_at_home = visual.update(|_, app| {
            harness.read_with(app, |harness, app| {
                harness
                    .tabs
                    .read_with(app, |tabs, _| tabs.scroll_handle.bounds())
            })
        });
        let first_at_home = visual
            .debug_bounds(FIRST_SELECTOR)
            .expect("first tab remains mounted after Home");
        assert!(
            first_at_home.left() >= viewport_at_home.left()
                && first_at_home.right() <= viewport_at_home.right(),
            "Home must reveal the focused tab completely within the viewport"
        );
        let home_focus_is_current = visual.update(|window, app| {
            harness.read_with(app, |harness, app| {
                harness.tabs.read_with(app, |tabs, _| {
                    tabs.roving_focus_tab_id.as_ref() == Some(&first_tab_id)
                        && tabs
                            .tab_focus_handles
                            .get(&first_tab_id)
                            .is_some_and(|focus| focus.is_focused(window))
                })
            })
        });
        assert!(
            home_focus_is_current,
            "Home must focus the first visible tab"
        );

        visual.update(|_, app| {
            let tabs = harness.read(app).tabs.clone();
            tabs.update(app, |tabs, _| {
                let max_offset = tabs.scroll_handle.max_offset();
                tabs.scroll_handle
                    .set_offset(gpui::point(-max_offset.x, px(0.)));
            });
        });
        draw(visual);
        let viewport_after_manual_scroll = visual.update(|_, app| {
            harness.read_with(app, |harness, app| {
                harness
                    .tabs
                    .read_with(app, |tabs, _| tabs.scroll_handle.bounds())
            })
        });
        let first_after_manual_scroll = visual
            .debug_bounds(FIRST_SELECTOR)
            .expect("focused first tab remains mounted after manual scroll");
        assert!(
            first_after_manual_scroll.left() < viewport_after_manual_scroll.left(),
            "manual scrolling must move the already-focused first tab out of view"
        );

        visual.simulate_keystrokes("home");
        draw(visual);
        let viewport_after_same_tab_home = visual.update(|_, app| {
            harness.read_with(app, |harness, app| {
                harness
                    .tabs
                    .read_with(app, |tabs, _| tabs.scroll_handle.bounds())
            })
        });
        let first_after_same_tab_home = visual
            .debug_bounds(FIRST_SELECTOR)
            .expect("focused first tab remains mounted after repeated Home");
        assert!(
            first_after_same_tab_home.left() >= viewport_after_same_tab_home.left()
                && first_after_same_tab_home.right() <= viewport_after_same_tab_home.right(),
            "Home must reveal a target that is already focused after manual scrolling"
        );
        let same_tab_home_kept_focus = visual.update(|window, app| {
            harness.read_with(app, |harness, app| {
                harness.tabs.read_with(app, |tabs, _| {
                    tabs.roving_focus_tab_id.as_ref() == Some(&first_tab_id)
                        && tabs
                            .tab_focus_handles
                            .get(&first_tab_id)
                            .is_some_and(|focus| focus.is_focused(window))
                })
            })
        });
        assert!(
            same_tab_home_kept_focus,
            "Home should retain the first tab focus"
        );

        visual.simulate_keystrokes("shift-end alt-space");
        draw(visual);
        let focus_after_modified_keys = visual.update(|window, app| {
            harness.read_with(app, |harness, app| {
                let roving_focus_is_first = harness.tabs.read_with(app, |tabs, _| {
                    tabs.roving_focus_tab_id.as_ref() == Some(&first_tab_id)
                });
                let events_are_empty = harness.events.borrow().is_empty();
                roving_focus_is_first
                    && events_are_empty
                    && harness.tabs.read_with(app, |tabs, _| {
                        tabs.tab_focus_handles
                            .get(&first_tab_id)
                            .is_some_and(|focus| focus.is_focused(window))
                    })
            })
        });
        assert!(
            focus_after_modified_keys,
            "Shift navigation and Alt+Space must not be consumed as local tab actions"
        );
    }

    /// Allow for real repaints between pressing and releasing buttons, to avoid missing button
    /// states in the next frame due to testing errors during the same frame. This also covers three
    /// types of themes, empty label bars, and overflow layouts. Right-click only to open the
    /// selector, without creating a local session.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn create_terminal_click_survives_a_frame_between_press_and_release(cx: &mut TestAppContext) {
        use kerminal_application::preferences::ThemeMode;

        for (count, mode) in [
            (0, ThemeMode::Light),
            (2, ThemeMode::Dark),
            (12, ThemeMode::System),
        ] {
            let (harness, visual) = fixture_with_tab_count(cx, count);
            visual.update(|window, app| {
                harness.update(app, |_, cx| {
                    crate::theme::apply_theme_mode(mode, window.appearance(), cx);
                });
            });
            draw(visual);
            let bounds = visual
                .debug_bounds("workspace-tabs-create-terminal")
                .expect("create button is rendered in every tab layout");
            let position = bounds.center();
            let down = visual.update(|window, app| {
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                        position,
                        button: gpui::MouseButton::Left,
                        ..Default::default()
                    }),
                    app,
                )
            });
            assert!(
                !down.propagate,
                "the title-bar command must consume its press before native window handling"
            );
            draw(visual);
            visual.update(|_, app| {
                harness.read_with(app, |harness, _| {
                    assert!(
                        harness.create_events.borrow().is_empty(),
                        "pressing alone must not create a terminal"
                    );
                });
            });
            visual.simulate_mouse_up(position, gpui::MouseButton::Left, Modifiers::default());
            draw(visual);
            visual.update(|_, app| {
                harness.read_with(app, |harness, _| {
                    assert_eq!(
                        *harness.create_events.borrow(),
                        vec![WorkspaceTabsCreateEvent::Local]
                    );
                });
            });
            visual.simulate_mouse_down(position, gpui::MouseButton::Right, Modifiers::default());
            visual.simulate_mouse_up(position, gpui::MouseButton::Right, Modifiers::default());
            draw(visual);
            visual.update(|_, app| {
                harness.read_with(app, |harness, app| {
                    assert!(harness.tabs.read(app).is_create_target_picker_open());
                    assert_eq!(
                        *harness.create_events.borrow(),
                        vec![WorkspaceTabsCreateEvent::Local]
                    );
                });
            });
        }
    }

    /// The keyboard confirmation should execute the same create command as the left-click
    /// operation. It cannot be interrupted by the popovers that can carry right-click selectors. In
    /// an empty workspace, only the plus sign participates in the Tab order. After the context menu
    /// is closed, the user must return to the original button, allowing continued keyboard
    /// operations.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn create_terminal_keyboard_confirmation_matches_primary_click(cx: &mut TestAppContext) {
        let (harness, visual) = fixture_with_tab_count(cx, 0);
        visual.update(|window, app| window.focus_next(app));
        draw(visual);
        let trigger_focus = visual.update(|window, app| window.focused(app));
        assert!(trigger_focus.is_some());
        for (index, key) in ["enter", "space"].into_iter().enumerate() {
            visual.simulate_keystrokes(key);
            draw(visual);
            visual.update(|_, app| {
                harness.read_with(app, |harness, app| {
                    assert_eq!(
                        *harness.create_events.borrow(),
                        vec![WorkspaceTabsCreateEvent::Local; index + 1]
                    );
                    assert!(!harness.tabs.read(app).is_create_target_picker_open());
                });
            });
        }
        visual.simulate_keystrokes("shift-f10");
        draw(visual);
        visual.update(|_, app| {
            harness.read_with(app, |harness, app| {
                assert!(harness.tabs.read(app).is_create_target_picker_open());
                assert_eq!(
                    *harness.create_events.borrow(),
                    vec![WorkspaceTabsCreateEvent::Local; 2]
                );
            });
        });
        visual.simulate_keystrokes("escape");
        draw(visual);
        visual.update(|window, app| {
            harness.read_with(app, |harness, app| {
                assert!(!harness.tabs.read(app).is_create_target_picker_open());
                assert_eq!(window.focused(app), trigger_focus);
            });
        });
    }

    /// A click at the measured label center activates that TabId; the rounded active face stays within the label box without overlapping siblings.
    ///
    /// @author kongweiguang
    #[gpui::test]
    fn tab_chrome_hitbox_activates_target_without_expanding_active_body(cx: &mut TestAppContext) {
        let (harness, visual) = fixture(cx);
        let active_box = visual
            .debug_bounds("workspace-tab-hitbox-tab-chrome-first")
            .expect("active tab outer hitbox is measured");
        let active_body = visual
            .debug_bounds("workspace-tab-active-body-tab-chrome-first")
            .expect("active tab body is measured");
        let target_box = visual
            .debug_bounds("workspace-tab-hitbox-tab-chrome-second")
            .expect("target tab hitbox is measured");
        let active_close = visual
            .debug_bounds("workspace-tab-close-tab-chrome-first")
            .expect("active close button has a stable hitbox");
        let target_close = visual
            .debug_bounds("workspace-tab-close-tab-chrome-second")
            .expect("inactive close button has a stable hitbox");
        let tabs_bounds = visual
            .debug_bounds("workspace-tabs-view")
            .expect("workspace tab view has a stable measured region");
        let harness_bounds = visual
            .debug_bounds("workspace-tabs-chrome-harness")
            .expect("title bar inset has a stable measured region");
        let create_button = visual
            .debug_bounds("workspace-tabs-create-terminal")
            .expect("new tab button is measured");
        let trailing_drag_space = visual
            .debug_bounds("workspace-tabs-trailing-drag-space")
            .expect("unused viewport space has a dedicated hitbox");

        assert_eq!(active_box.size.width.as_f32(), 180.);
        assert!(
            (active_box.origin.x - tabs_bounds.origin.x).as_f32().abs() < 0.5,
            "the first tab must not add an inset inside the workspace tab view"
        );
        assert!(
            ((active_box.origin.x - harness_bounds.origin.x) - px(4.))
                .as_f32()
                .abs()
                < 0.5,
            "the first tab must align to the title bar's shared 4px leading inset"
        );
        assert!(
            ((active_body.origin.x - active_box.origin.x) - px(1.))
                .as_f32()
                .abs()
                < 0.5
                && ((active_body.origin.y - active_box.origin.y) - px(1.))
                    .as_f32()
                    .abs()
                    < 0.5
                && ((active_body.size.width + px(2.)) - active_box.size.width)
                    .as_f32()
                    .abs()
                    < 0.5
                && ((active_body.size.height + px(2.)) - active_box.size.height)
                    .as_f32()
                    .abs()
                    < 0.5,
            "the full rounded active face must sit one border pixel inside the tab bounds"
        );
        let active_close_trailing_inset = active_box.origin.x + active_box.size.width
            - active_close.origin.x
            - active_close.size.width;
        let inactive_close_trailing_inset = target_box.origin.x + target_box.size.width
            - target_close.origin.x
            - target_close.size.width;
        assert!(
            (active_close_trailing_inset - inactive_close_trailing_inset)
                .as_f32()
                .abs()
                < 0.5,
            "active state must not shift the stable close-button target"
        );
        assert!(
            (active_close_trailing_inset - px(11.)).as_f32().abs() < 0.5,
            "the close target must include the shared 10px inset and 1px tab border"
        );
        assert!(trailing_drag_space.size.width > px(0.));
        assert!(
            trailing_drag_space.origin.x >= create_button.origin.x + create_button.size.width,
            "the native drag area must start after the independent create button"
        );

        let click_position = point(
            target_box.origin.x + target_box.size.width / 2.,
            target_box.origin.y + target_box.size.height / 2.,
        );
        visual.simulate_click(click_position, Modifiers::default());
        visual.run_until_parked();

        visual.update(|_, app| {
            harness.read_with(app, |harness, _| {
                assert_eq!(
                    *harness.events.borrow(),
                    vec![WorkspaceTabEvent::Activate(
                        TabId::parse("tab-chrome-second").unwrap()
                    )]
                );
            });
        });

        let create_button_center = point(
            create_button.origin.x + create_button.size.width / 2.,
            create_button.origin.y + create_button.size.height / 2.,
        );
        visual.simulate_click(create_button_center, Modifiers::default());
        visual.run_until_parked();
        visual.update(|_, app| {
            harness.read_with(app, |harness, _| {
                assert_eq!(
                    *harness.create_events.borrow(),
                    vec![WorkspaceTabsCreateEvent::Local]
                );
            });
        });
    }
}
