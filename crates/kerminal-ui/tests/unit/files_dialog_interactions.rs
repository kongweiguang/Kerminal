//! The file pop-up verifies the entity borrowing, submits for anti-duplication, and allows continued operation in case of failure.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, MouseButton, ParentElement as _, Render,
    Styled as _, Subscription, TestAppContext, VisualTestContext, Window, div, px, size,
};
use kerminal_core::model::{
    files::{ConflictPolicy, FileEntryKind, TransferKind, TransferRequest},
    identity::HostId,
};
use tokio::runtime::Runtime;

use super::{FileTargetNameLookup, FilesPane, action_test_support as support};

/// The conflict plan only references isolated endpoints, retaining the actual batch locks and directory generations. This allows the policy buttons to be processed through the normal processing boundaries.
fn seed_conflict(pane: &mut FilesPane, cx: &mut Context<FilesPane>) {
    use super::{
        BatchEnqueueLabels, PendingTransferConflict, TransferBatchPlan, TransferConflict,
        TransferConflictKind, TransferEnqueueItem, TransferTargetSnapshot,
    };

    let directory = pane.panels[1].endpoint.clone();
    support::seed_listing(pane, 1, 7, Vec::new());
    assert!(pane.begin_transfer_submission(cx));
    pane.pending_transfer_conflict = Some(PendingTransferConflict {
        plan: TransferBatchPlan {
            items: vec![TransferEnqueueItem {
                name: "report.txt".into(),
                request: TransferRequest {
                    source: support::remote_endpoint(&HostId::new(), "/source/report.txt"),
                    destination: support::remote_entry(
                        &directory,
                        "report.txt",
                        FileEntryKind::File,
                    )
                    .endpoint,
                    kind: TransferKind::File,
                    conflict_policy: ConflictPolicy::Rename,
                    idle_timeout_seconds: None,
                },
                external_target_lease: None,
            }],
            total: 1,
            included_by_selected_directories: 0,
            issues: Vec::new(),
            labels: BatchEnqueueLabels {
                action_zh: "测试传输已入队",
                action_en: "Test transfer queued",
            },
            target: TransferTargetSnapshot {
                side: 1,
                endpoint: directory,
                generation: 7,
            },
        },
        conflicts: vec![TransferConflict {
            item_index: 0,
            kind: TransferConflictKind::Existing,
        }],
    });
    cx.notify();
}

struct DialogHarness {
    pane: Entity<FilesPane>,
    _observe: Subscription,
}

impl Render for DialogHarness {
    /// Use production pop-up content and real buttons; the host only provides a window, avoiding direct calls to `owner` to conceal reentrancy of events.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dialog = self
            .pane
            .update(cx, |pane, cx| pane.render_global_dialog(window, cx));
        div().size_full().children(dialog)
    }
}

/// All file ports reject actual I/O operations; windows retain the ability to subscribe to events related to inputs and button interactions, as well as manage the lifecycle of entities.
fn fixture(
    app: &mut TestAppContext,
) -> (
    Runtime,
    Entity<FilesPane>,
    Arc<support::MutationCalls>,
    &mut VisualTestContext,
) {
    app.update(crate::init);
    let (runtime, files, transfers, executor, mutations) = support::services();
    let endpoint = support::remote_endpoint(&HostId::new(), "/srv/dialogs");
    let mounted = Rc::new(RefCell::new(None));
    let slot = mounted.clone();
    let (_, visual) = app.add_window_view(move |window, cx| {
        let pane = cx.new(|_| {
            let mut pane = FilesPane::new(
                files,
                transfers,
                executor,
                FileTargetNameLookup::default(),
                endpoint,
            );
            pane.initialized = true;
            pane.compact_layout = true;
            pane.active_side = 1;
            pane
        });
        *slot.borrow_mut() = Some(pane.clone());
        let harness = cx.new(|cx| DialogHarness {
            _observe: cx.observe(&pane, |_, _, cx| cx.notify()),
            pane,
        });
        gpui_kit::base::Root::new(harness, window, cx)
    });
    visual.simulate_resize(size(px(800.), px(600.)));
    let pane = mounted.borrow_mut().take().expect("dialog pane mounted");
    support::draw(visual);
    (runtime, pane, mutations, visual)
}

/// The mouse is directed to the actual button bounds observed through the Kit. After confirming that the entire hit range is visible, click on the button.
fn click(visual: &mut VisualTestContext, id: &str) {
    support::draw(visual);
    let bounds = visual.update(|window, _| {
        gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
            .filter(|button| button.visible())
            .expect("production dialog button is visible")
            .bounds()
    });
    let position = bounds.center();
    visual.simulate_mouse_move(position, None, Default::default());
    visual.simulate_mouse_down(position, MouseButton::Left, Default::default());
    visual.simulate_mouse_up(position, MouseButton::Left, Default::default());
    support::draw(visual);
}

/// Explicitly promote the isolation runtime, making "waiting" and "confirmation completed" two controllable stages.
fn settle(runtime: &Runtime, visual: &mut VisualTestContext) {
    for _ in 0..8 {
        support::draw(visual);
        runtime.block_on(tokio::task::yield_now());
    }
    support::draw(visual);
}

/// To cancel, the current form must be released using the “Production” button. Additionally, it is not allowed to recursively borrow the same FilesPane or submit files again.
#[gpui_kit::test]
fn cancel_button_closes_each_file_form_without_submitting(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, pane, mutations, visual) = fixture(app);
    for kind in ["create", "rename", "permissions", "delete"] {
        visual.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                let directory = pane.panels[1].endpoint.clone();
                let mut entry =
                    support::remote_entry(&directory, "report.txt", FileEntryKind::File);
                entry.permissions = Some(0o644);
                pane.panels[1].selected = Some(entry.clone());
                match kind {
                    "create" => pane.prepare_create_directory(window, cx),
                    "rename" => pane.prepare_rename(window, cx),
                    "permissions" => pane.prepare_permissions(1, window, cx),
                    "delete" => {
                        pane.delete_confirmation = Some(vec![entry]);
                        cx.notify();
                    }
                    _ => unreachable!(),
                }
                assert!(pane.pending_global_dialog());
            });
        });
        click(visual, "files-global-dialog-cancel");
        visual.update(|_, cx| assert!(!pane.read(cx).pending_global_dialog(), "{kind}"));
    }
    runtime.block_on(tokio::task::yield_now());
    for count in [
        &mutations.create_directory,
        &mutations.rename,
        &mutations.chmod,
        &mutations.delete,
    ] {
        assert_eq!(count.load(Ordering::Acquire), 0);
    }
}

/// When the confirmation button is actually clicked and multiple hits are made, if the port attempt fails, the name draft will be retained. It allows for corrections, retries, and cancellations.
#[gpui_kit::test]
fn name_confirm_buttons_reject_reentry_and_keep_failed_drafts(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, pane, mutations, visual) = fixture(app);
    for rename in [false, true] {
        let draft = if rename {
            "revised.txt"
        } else {
            "/srv/dialogs/new"
        };
        visual.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                if rename {
                    let entry = support::remote_entry(
                        &pane.panels[1].endpoint,
                        "report.txt",
                        FileEntryKind::File,
                    );
                    pane.panels[1].selected = Some(entry);
                    pane.prepare_rename(window, cx);
                } else {
                    pane.prepare_create_directory(window, cx);
                }
                pane.name_input
                    .as_ref()
                    .expect("name input")
                    .update(cx, |input, cx| {
                        input.set_value(draft, window, cx);
                    });
            });
        });
        click(visual, "files-global-dialog-confirm");
        click(visual, "files-global-dialog-confirm");
        visual.update(|_, cx| {
            pane.update(cx, |pane, cx| {
                assert!(pane.name_action_busy);
                pane.load_panel(1, cx);
            });
        });
        settle(&runtime, visual);
        let count = if rename {
            &mutations.rename
        } else {
            &mutations.create_directory
        };
        assert_eq!(count.load(Ordering::Acquire), 1);
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            assert!(!pane.name_action_busy);
            assert!(pane.status.is_some());
            assert!(pane.pending_global_dialog());
            assert_eq!(
                pane.name_input
                    .as_ref()
                    .expect("kept input")
                    .read(cx)
                    .value(),
                draft
            );
        });
        click(visual, "files-global-dialog-confirm");
        settle(&runtime, visual);
        assert_eq!(count.load(Ordering::Acquire), 2);
        click(visual, "files-global-dialog-cancel");
        visual.update(|_, cx| assert!(!pane.read(cx).pending_global_dialog()));
    }
}

/// The confirmation for deletion must be processed through the production button once; even if it fails, a understandable result should be displayed. Reentrancy cannot be performed within the callback.
#[gpui_kit::test]
fn delete_confirm_button_submits_the_frozen_selection_once(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, pane, mutations, visual) = fixture(app);
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            let entry =
                support::remote_entry(&pane.panels[1].endpoint, "report.txt", FileEntryKind::File);
            *mutations.directory_listing.lock().expect("listing fixture") =
                Some(kerminal_core::model::files::DirectoryListing {
                    directory: pane.panels[1].endpoint.clone(),
                    entries: vec![entry.clone()],
                });
            pane.panels[1].selected = Some(entry.clone());
            pane.delete_confirmation = Some(vec![entry]);
            cx.notify();
        });
    });
    click(visual, "files-global-dialog-confirm");
    visual.update(|_, cx| assert!(!pane.read(cx).pending_global_dialog()));
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.delete_selected(cx);
            assert!(
                !pane.pending_global_dialog(),
                "an accepted deletion must reject resubmission"
            );
            pane.load_panel(1, cx);
        });
    });
    settle(&runtime, visual);
    assert_eq!(mutations.delete.load(Ordering::Acquire), 1);
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(!pane.delete_action_busy);
        assert!(
            pane.panels[1].listing.is_some(),
            "successful refresh is independent of delete failure"
        );
        assert!(
            pane.status
                .as_deref()
                .is_some_and(|status| status.contains("report.txt"))
        );
    });
}

/// After deletion, the new generation of navigation entries will be retained; the old acknowledgment cannot be reread, and the currently reading directory will be abandoned.
#[gpui_kit::test]
fn late_delete_receipt_preserves_pending_navigation(app: &mut TestAppContext) {
    let (runtime, pane, mutations, visual) = fixture(app);
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            let entry =
                support::remote_entry(&pane.panels[1].endpoint, "report.txt", FileEntryKind::File);
            pane.panels[1].selected = Some(entry.clone());
            pane.delete_confirmation = Some(vec![entry]);
            cx.notify();
        });
    });
    click(visual, "files-global-dialog-confirm");
    let navigation_generation = visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            let next = support::remote_endpoint(&HostId::new(), "/srv/next");
            *mutations.directory_listing.lock().expect("next listing") =
                Some(kerminal_core::model::files::DirectoryListing {
                    directory: next.clone(),
                    entries: Vec::new(),
                });
            pane.open_endpoint_on_side(1, next, cx);
            pane.status = Some("new target feedback".into());
            pane.panels[1].generation
        })
    });
    settle(&runtime, visual);
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(!pane.delete_action_busy);
        assert_eq!(pane.panels[1].generation, navigation_generation);
        assert_eq!(pane.status.as_deref(), Some("new target feedback"));
    });
}

/// The operation related to the name will be canceled after the directory navigation is completed. However, the ownership still remains with the current owner. Any failures due to delays cannot overwrite the new directory.
#[gpui_kit::test]
fn late_name_receipts_preserve_new_navigation_and_release_busy(app: &mut TestAppContext) {
    let (runtime, pane, mutations, visual) = fixture(app);
    for rename in [false, true] {
        visual.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                pane.panels[1].selected = Some(support::remote_entry(
                    &pane.panels[1].endpoint,
                    "report.txt",
                    FileEntryKind::File,
                ));
                if rename {
                    pane.prepare_rename(window, cx);
                } else {
                    pane.prepare_create_directory(window, cx);
                }
            });
        });
        click(visual, "files-global-dialog-confirm");
        let navigation_generation = visual.update(|_, cx| {
            pane.update(cx, |pane, cx| {
                let next = support::remote_endpoint(&HostId::new(), "/srv/next");
                *mutations.directory_listing.lock().expect("next listing") =
                    Some(kerminal_core::model::files::DirectoryListing {
                        directory: next.clone(),
                        entries: Vec::new(),
                    });
                pane.open_endpoint_on_side(1, next, cx);
                assert!(
                    pane.name_action.is_none(),
                    "navigation dismisses the old form"
                );
                assert!(
                    pane.name_action_busy,
                    "navigation must not release submitted work"
                );
                pane.status = Some("new target feedback".into());
                pane.panels[1].generation
            })
        });
        settle(&runtime, visual);
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            assert!(!pane.name_action_busy);
            assert_eq!(pane.panels[1].generation, navigation_generation);
            assert_eq!(pane.status.as_deref(), Some("new target feedback"));
        });
    }
}

/// For each strategy and cancel operation, click the actual button to prevent any closure from reentrancing the owner; the cancel operation does not apply to any queue tasks.
#[gpui_kit::test]
fn transfer_conflict_buttons_release_the_dialog_without_entity_reentry(app: &mut TestAppContext) {
    let (runtime, pane, _, visual) = fixture(app);
    for action in ["cancel", "overwrite", "rename", "skip"] {
        visual.update(|_, cx| pane.update(cx, seed_conflict));
        click(visual, &format!("files-transfer-conflict-{action}"));
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            assert!(pane.pending_transfer_conflict.is_none(), "{action}");
            assert_eq!(pane.transfer_submission_busy, action != "cancel");
            assert_eq!(pane.queue.conflict_policy, ConflictPolicy::Rename);
        });
        settle(&runtime, visual);
        visual.update(|_, cx| assert!(!pane.read(cx).transfer_submission_busy, "{action}"));
    }
}

/// The target has become invalid, and only its display information needs to be removed. The old creation/renaming notifications must release their exclusive status, and no errors should be caused by the new target overriding the old one.
#[gpui_kit::test]
fn lost_target_name_receipts_release_busy_before_accepting_a_new_form(app: &mut TestAppContext) {
    let (runtime, pane, _, visual) = fixture(app);
    for rename in [false, true] {
        visual.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
                if rename {
                    pane.panels[1].selected = Some(support::remote_entry(
                        &pane.panels[1].endpoint,
                        "report.txt",
                        FileEntryKind::File,
                    ));
                    pane.prepare_rename(window, cx);
                } else {
                    pane.prepare_create_directory(window, cx);
                }
            });
        });
        click(visual, "files-global-dialog-confirm");
        visual.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                assert!(pane.name_action_busy);
                pane.set_current_terminal_target(None, None, None, cx);
                assert!(pane.name_action.is_none());
                assert!(
                    pane.name_action_busy,
                    "submitted work still owns its busy state"
                );
                pane.prepare_create_directory(window, cx);
                pane.prepare_rename(window, cx);
                pane.panels[1].selected = Some(support::remote_entry(
                    &pane.panels[1].endpoint,
                    "next.txt",
                    FileEntryKind::File,
                ));
                pane.prepare_permissions(1, window, cx);
                assert!(
                    !pane.pending_global_dialog(),
                    "new form must wait for the old receipt"
                );
                pane.status = Some("new target feedback".into());
            });
        });
        settle(&runtime, visual);
        visual.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                assert!(!pane.name_action_busy);
                assert_eq!(pane.status.as_deref(), Some("new target feedback"));
                pane.prepare_create_directory(window, cx);
                assert!(
                    pane.pending_global_dialog(),
                    "new work is usable after the old receipt"
                );
            });
        });
        click(visual, "files-global-dialog-cancel");
    }
}

/// Confirm permissions using the real button. After leaving the target, any failures due to lateness will only involve cleaning up the original request. The currently selected or status will not be changed.
#[gpui_kit::test]
fn stale_permission_receipt_keeps_new_target_state_and_releases_busy(app: &mut TestAppContext) {
    use std::sync::atomic::Ordering;

    let (runtime, pane, mutations, visual) = fixture(app);
    visual.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
            let mut entry =
                support::remote_entry(&pane.panels[1].endpoint, "report.txt", FileEntryKind::File);
            entry.permissions = Some(0o644);
            pane.panels[1].selected = Some(entry);
            pane.prepare_permissions(1, window, cx);
        });
    });
    click(visual, "files-global-dialog-confirm");
    click(visual, "files-global-dialog-confirm");
    let next = visual.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            assert!(pane.permissions.busy);
            pane.set_current_terminal_target(None, None, None, cx);
            assert!(!pane.pending_global_dialog());
            let next =
                support::remote_entry(&pane.panels[1].endpoint, "next.txt", FileEntryKind::File);
            pane.panels[1].selected = Some(next.clone());
            pane.status = Some("new target feedback".into());
            pane.prepare_create_directory(window, cx);
            assert!(
                pane.name_action.is_none(),
                "permission request keeps exclusive ownership"
            );
            next
        })
    });
    settle(&runtime, visual);
    assert_eq!(mutations.chmod.load(Ordering::Acquire), 1);
    visual.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            assert!(!pane.permissions.busy);
            assert_eq!(pane.status.as_deref(), Some("new target feedback"));
            assert_eq!(
                pane.panels[1]
                    .selected
                    .as_ref()
                    .map(|entry| &entry.endpoint),
                Some(&next.endpoint)
            );
            assert!(pane.panels[1].pending_selection.is_none());
            pane.prepare_create_directory(window, cx);
            assert!(pane.pending_global_dialog());
        });
    });
}

/// When there is no old list, the directory error only appears once, within the inline cards of the
/// list. The footer information is omitted. If the retry fails, an additional confirmation will be
/// displayed. Additionally, TCP failures cannot be mistaken for problems with the known_hosts
/// records, thus requiring a separate confirmation step.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_error_renders_single_inline_failure_with_retry(app: &mut TestAppContext) {
    let host = HostId::new();
    let endpoint = support::remote_endpoint(&host, "/srv/unreachable");
    let failed = endpoint.clone();
    let bound = endpoint.clone();
    let (runtime, pane, _mutations, visual) = support::window_fixture(app, endpoint, move |pane| {
        pane.compact_layout = true;
        pane.active_side = 1;
        pane.current_terminal_endpoint = Some(bound);
        pane.panels[1].set_listing(None);
        pane.panels[1].failed_directory = Some(failed);
        pane.panels[1].directory_error = Some(super::localized_error(
            &kerminal_core::AppError::infrastructure("SSH TCP connection failed"),
        ));
    });
    visual.simulate_resize(size(px(800.), px(600.)));
    settle(&runtime, visual);
    let retry = visual.update(|window, _| {
        let visible = |id: &str| {
            gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
                .filter(|element| element.visible())
                .is_some()
        };
        assert!(
            !visible("files-retry-directory"),
            "the bottom bar must not repeat the same directory error"
        );
        let retry = gpui_kit::base::test_support::find(
            window,
            &[],
            &"files-directory-error-retry-1".to_owned().into(),
        )
        .expect("the inline retry entry is rendered");
        assert!(
            retry.visible(),
            "the inline error card keeps the retry entry"
        );
        retry
    });
    // The horizontal center assertion ensures that the button is pushed to the right edge during regression; the vertical assertion only confirms that the button remains in the lower half of the card.
    let retry_bounds = retry.bounds();
    let list_bounds = visual
        .debug_bounds("files-browser-list-1")
        .expect("the list container is rendered");
    let list_center = list_bounds.center();
    let retry_center = retry_bounds.center();
    assert!(
        (retry_center.x - list_center.x).abs() <= px(1.),
        "retry must share the error card's horizontal center: retry={retry_bounds:?}, list={list_bounds:?}"
    );
    assert!(
        retry_center.y > list_center.y,
        "retry must sit in the lower half of the card, below the list center: retry={retry_bounds:?}, list={list_bounds:?}"
    );
    visual.update(|_, cx| {
        pane.update(cx, |pane, _| {
            let message = pane.panels[1]
                .directory_error
                .as_deref()
                .expect("directory failure detail");
            assert_ne!(
                message, "SSH TCP connection failed",
                "the raw transport context must be localized for users"
            );
            assert!(message.contains("SSH"), "detail keeps the failing subject");
        });
    });
}

/// When attempting to read the root directory in the tree view fails, an error message will be displayed. The error details and the entry for retrying are the same as those in the list.
///
/// @author kongweiguang
#[gpui_kit::test]
fn tree_view_reuses_inline_directory_error_and_retry(app: &mut TestAppContext) {
    let host = HostId::new();
    let endpoint = support::remote_endpoint(&host, "/srv/unreachable");
    let failed = endpoint.clone();
    let bound = endpoint.clone();
    let (runtime, _pane, _mutations, visual) =
        support::window_fixture(app, endpoint, move |pane| {
            pane.compact_layout = true;
            pane.active_side = 1;
            pane.view_mode = super::view_mode::FilesViewMode::Tree;
            pane.current_terminal_endpoint = Some(bound);
            pane.panels[1].set_listing(None);
            pane.panels[1].failed_directory = Some(failed);
            pane.panels[1].directory_error =
                Some("无法连接 SSH 主机，请检查网络、地址和端口后重试。".into());
        });
    visual.simulate_resize(size(px(800.), px(600.)));
    settle(&runtime, visual);
    visual.update(|window, _| {
        let visible = |id: &str| {
            gpui_kit::base::test_support::find(window, &[], &id.to_owned().into())
                .filter(|element| element.visible())
                .is_some()
        };
        assert!(
            visible("files-directory-error-retry-1"),
            "tree mode shows the same inline retry as the list"
        );
        assert!(
            !visible("files-retry-directory"),
            "the bottom bar must not repeat the same directory error"
        );
    });
}

/// The summary of the same task and the recovery records share the same card; a high-level comparison with the list prevents additional rendering of orphan cards.
///
/// @author kongweiguang
#[gpui_kit::test]
fn linked_recovery_shares_the_summary_card_without_maintenance_buttons(app: &mut TestAppContext) {
    let (summary, recovery) = transfer_card_fixture();
    let linked_id = summary.id.clone();
    let (runtime, pane, _mutations, visual) = support::window_fixture(
        app,
        support::remote_endpoint(&HostId::new(), "/srv"),
        move |pane| {
            pane.compact_layout = true;
            pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
            pane.queue_watch_started = true;
            pane.transfer_rows = vec![summary];
            pane.transfer_recovery_rows = vec![recovery];
        },
    );
    visual.simulate_resize(size(px(800.), px(1000.)));
    settle(&runtime, visual);
    let linked_list = visual.update(|window, _| {
        let card = window
            .debug_selector_bounds(&format!("rr-files-transfer-{linked_id}"))
            .expect("the linked summary card is rendered");
        let list = window
            .debug_selector_bounds("rr-files-transfer-list")
            .expect("the expanded transfer list is rendered");
        assert!(
            list.size.height >= card.size.height && card.size.height > px(0.),
            "the summary card must fit in the list: card={card:?}, list={list:?}"
        );
        for prefix in [
            "recovery-inspect",
            "recovery-locate",
            "recovery-archive",
            "recovery-staging",
        ] {
            let id = format!("{prefix}-{linked_id}");
            assert!(
                gpui_kit::base::test_support::find(window, &[], &id.clone().into()).is_none(),
                "unexpected maintenance button: {id}"
            );
        }
        list
    });
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.transfer_recovery_rows.clear();
            cx.notify();
        });
    });
    support::draw(visual);
    visual.update(|window, _| {
        let summary_only = window
            .debug_selector_bounds("rr-files-transfer-list")
            .expect("the summary-only list is rendered");
        assert_eq!(
            linked_list.size.height, summary_only.size.height,
            "linking a recovery record must not create another card"
        );
    });
}

/// The placeholder still needs to form a non-empty list for the orphan recovery records. If this record is removed, the list disappears, indicating that the card is not a placeholder with no content.
///
/// @author kongweiguang
#[gpui_kit::test]
fn orphan_recovery_keeps_its_own_card(app: &mut TestAppContext) {
    let (_summary, mut recovery) = transfer_card_fixture();
    recovery.id = kerminal_core::model::identity::TransferId::new();
    let orphan_id = recovery.id.clone();
    let (runtime, pane, _mutations, visual) = support::window_fixture(
        app,
        support::remote_endpoint(&HostId::new(), "/srv"),
        move |pane| {
            pane.compact_layout = true;
            pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
            pane.queue_watch_started = true;
            pane.transfer_recovery_rows = vec![recovery];
        },
    );
    visual.simulate_resize(size(px(800.), px(600.)));
    settle(&runtime, visual);
    visual.update(|window, _| {
        let list = window
            .debug_selector_bounds("rr-files-transfer-list")
            .expect("the orphan recovery list is rendered");
        assert!(
            list.size.height > px(0.),
            "the orphan recovery card occupies visible list space"
        );
        for prefix in [
            "recovery-inspect",
            "recovery-locate",
            "recovery-archive",
            "recovery-staging",
        ] {
            let id = format!("{prefix}-{orphan_id}");
            assert!(
                gpui_kit::base::test_support::find(window, &[], &id.clone().into()).is_none(),
                "unexpected maintenance button: {id}"
            );
        }
    });
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            pane.transfer_recovery_rows.clear();
            cx.notify();
        });
    });
    support::draw(visual);
    visual.update(|window, _| {
        assert!(
            window
                .debug_selector_bounds("rr-files-transfer-list")
                .is_none(),
            "without the orphan record there is no recovery list"
        );
    });
}

/// Reuse the real-world domain summaries and bind them to the test panel sources. This helps prevent manual Data Transfer Objects from bypassing the rules governing ownership within the production environment.
///
/// @author kongweiguang
fn transfer_card_fixture() -> (
    kerminal_core::model::files::TransferSummary,
    kerminal_core::transfers::TransferRecoveryRecord,
) {
    use kerminal_core::model::files::{
        ConflictPolicy, FileEndpoint, TransferKind, TransferRequest, TransferStatus, TransferTask,
    };

    let request = TransferRequest {
        source: FileEndpoint::Local {
            path: std::path::PathBuf::from("report.zip"),
        },
        destination: FileEndpoint::Local {
            path: std::path::PathBuf::from(".kerminal-transfer/report.zip"),
        },
        kind: TransferKind::File,
        conflict_policy: ConflictPolicy::Rename,
        idle_timeout_seconds: None,
    };
    let mut summary =
        TransferTask::queued(kerminal_core::model::identity::TransferId::new(), request)
            .expect("fixture endpoints are distinct")
            .summary();
    summary.status = TransferStatus::Failed;
    summary.failure_kind = Some(kerminal_core::model::files::TransferFailureKind::CommitUnknown);
    let recovery = kerminal_core::transfers::TransferRecoveryRecord {
        id: summary.id.clone(),
        origin: Some(kerminal_core::transfers::TransferOrigin::SharedWorkbench),
        drag_staging: false,
        request: summary.request.clone(),
        actual_destination: None,
        checkpoint: None,
        staging_ownership: Vec::new(),
        cleanup_pending: true,
        commit_unknown: true,
        inspection: kerminal_core::transfers::TransferRecoveryInspection::Insufficient,
        archived: false,
    };
    (summary, recovery)
}

/// When maintaining the old list of items, even if the read operation fails, there should still be a real retry entry. The retry mechanism must ensure that it reaches the failure directory, and no independent business errors should be overwritten during the retry process.
///
/// @author kongweiguang
#[gpui_kit::test]
fn directory_retry_keeps_failed_target_and_independent_feedback(app: &mut TestAppContext) {
    use kerminal_core::model::files::DirectoryListing;

    for tree in [false, true] {
        let host = HostId::new();
        let original = support::remote_endpoint(&host, "/srv/original");
        let target = support::remote_endpoint(&host, "/srv/retry");
        let (runtime, pane, mutations, visual) =
            support::window_fixture(app, original.clone(), move |pane| {
                pane.queue_watch_started = true;
                pane.active_side = 1;
                if tree {
                    pane.view_mode = super::view_mode::FilesViewMode::Tree;
                }
                support::seed_listing(pane, 1, 7, Vec::new());
            });
        visual.simulate_resize(size(px(800.), px(600.)));
        visual.update(|_, cx| {
            pane.update(cx, |pane, cx| {
                pane.open_endpoint_on_side(1, target.clone(), cx);
            });
        });
        settle(&runtime, visual);
        visual.update(|_, cx| {
            pane.update(cx, |pane, cx| {
                assert_eq!(pane.panels[1].endpoint, original);
                assert_eq!(pane.panels[1].failed_directory.as_ref(), Some(&target));
                assert!(pane.visible_operation_status().is_some());
                pane.status = Some("independent mutation failure".into());
                cx.notify();
            });
        });
        *mutations.directory_listing.lock().expect("listing fixture") = Some(DirectoryListing {
            directory: target.clone(),
            entries: Vec::new(),
        });
        click(visual, "files-retry-directory");
        settle(&runtime, visual);
        visual.update(|_, cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.panels[1].endpoint, target);
            assert!(pane.panels[1].directory_error.is_none());
            assert!(pane.panels[1].failed_directory.is_none());
            assert_eq!(pane.status.as_deref(), Some("independent mutation failure"));
        });
    }
}

/// Double-click to enter, then return to the parent directory. Even if the path remains the same, it will still be considered a new navigation point. The old entries only release the “busy” status; they cannot resurrect any forms or overwrite the new feedback.
///
/// @author kongweiguang
#[gpui_kit::test]
fn returning_to_same_path_does_not_revive_previous_mutation(app: &mut TestAppContext) {
    let (runtime, pane, mutations, visual) = fixture(app);
    visual.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            pane.prepare_create_directory(window, cx);
            pane.name_input
                .as_ref()
                .expect("name input")
                .update(cx, |input, cx| {
                    input.set_value("new", window, cx);
                });
        });
    });
    click(visual, "files-global-dialog-confirm");
    visual.update(|_, cx| {
        pane.update(cx, |pane, cx| {
            assert!(pane.name_action_busy);
            let original = pane.panels[1].endpoint.clone();
            let child = support::remote_entry(&original, "child", FileEntryKind::Directory);
            pane.activate_entry(1, child, cx);
            pane.navigate_parent(1, cx);
            assert_eq!(pane.panels[1].endpoint, original);
            assert!(!pane.pending_global_dialog());
            *mutations.directory_listing.lock().expect("listing fixture") =
                Some(kerminal_core::model::files::DirectoryListing {
                    directory: original,
                    entries: Vec::new(),
                });
            pane.status = Some("returned navigation feedback".into());
        });
    });
    settle(&runtime, visual);
    visual.update(|_, cx| {
        let pane = pane.read(cx);
        assert!(!pane.name_action_busy);
        assert!(!pane.pending_global_dialog());
        assert_eq!(pane.status.as_deref(), Some("returned navigation feedback"));
    });
}
