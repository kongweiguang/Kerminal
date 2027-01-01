//! Follows must converge with the latest directory intent. The switch cancel and manual navigation each retain the right to make requests.
//!
//! @author kongweiguang

use gpui_kit::TestAppContext;
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    files::FileEndpoint,
    identity::{HostId, PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

use crate::features::files::{action_test_support as support, finish_panel_load_request};

/// Fixed the submitted list and trusted SSH candidates, ensuring that testing only depends on the order of inputs, rather than actual network latency.
///
/// @author kongweiguang
fn fixture(app: &mut TestAppContext, endpoint: FileEndpoint) -> support::FilesPaneFixture {
    support::entity_fixture(app, endpoint, |pane| {
        pane.compact_layout = true;
        pane.current_terminal_endpoint = Some(pane.panels[1].endpoint.clone());
        pane.current_terminal_binding = Some(UiSessionBinding {
            session_id: SessionId::new(),
            owner: SessionOwner::Ui {
                tab_id: TabId::new(),
                pane_id: PaneId::new(),
            },
            session_generation: 1,
        });
        support::seed_listing(pane, 1, 1, Vec::new());
    })
}

/// Whether changing terminals or reconnecting to the same host, it is necessary to keep the displayed list. Also, disabling the automatic reading that follows the closure of new sessions is important.
///
/// @author kongweiguang
#[gpui_kit::test]
fn rebinding_same_host_keeps_listing_and_follow_cancellation(app: &mut TestAppContext) {
    for reconnect in [false, true] {
        let host = HostId::new();
        let a = support::remote_endpoint(&host, "/srv/a");
        let b = support::remote_endpoint(&host, "/srv/b");
        let fixture = fixture(app, a.clone());
        app.update(|cx| {
            fixture.pane.update(cx, |pane, cx| {
                let binding = UiSessionBinding {
                    session_id: SessionId::new(),
                    owner: SessionOwner::Ui {
                        tab_id: TabId::new(),
                        pane_id: PaneId::new(),
                    },
                    session_generation: 1,
                };
                pane.current_terminal_binding = Some(binding.clone());
                pane.set_follow_terminal_directory(true, cx);
                let next_binding = UiSessionBinding {
                    session_id: if reconnect {
                        binding.session_id.clone()
                    } else {
                        SessionId::new()
                    },
                    owner: binding.owner,
                    session_generation: 2,
                };
                pane.set_current_terminal_target(Some(b.clone()), None, Some(next_binding), cx);
                let generation = pane.panels[1].generation;
                let token = pane.panels[1]
                    .root_request_cancellation
                    .as_ref()
                    .unwrap()
                    .cancellation
                    .clone();
                pane.set_follow_terminal_directory(false, cx);
                assert!(token.is_cancelled(), "新会话的自动读取必须响应关闭跟随");
                assert!(!pane.panels[1].loading);
                assert_eq!(pane.panels[1].endpoint, a);
                assert_eq!(pane.panels[1].listing.as_ref().unwrap().directory, a);
                assert!(!finish_panel_load_request(
                    pane.panels[1].generation,
                    generation,
                    &mut pane.panels[1].requested_endpoint,
                    &b,
                ));
                pane.set_follow_terminal_directory(true, cx);
                assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&b));
            })
        });
    }
}

/// When reconnecting and reporting the same CWD, it is still necessary to take over the old manual reading. It is important not to miss any changes in the session generation just because the directory strings are the same.
///
/// @author kongweiguang
#[gpui_kit::test]
fn reconnecting_same_directory_supersedes_manual_request(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let manual = support::remote_endpoint(&host, "/srv/manual");
    let fixture = fixture(app, a.clone());
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.open_endpoint_on_side(1, manual, cx);
            let token = pane.panels[1]
                .root_request_cancellation
                .as_ref()
                .unwrap()
                .cancellation
                .clone();
            let mut binding = pane.current_terminal_binding.clone().unwrap();
            binding.session_generation += 1;
            pane.set_current_terminal_target(Some(a.clone()), None, Some(binding), cx);
            assert!(token.is_cancelled());
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&a));
            pane.set_follow_terminal_directory(false, cx);
            assert!(!pane.panels[1].loading);
            assert_eq!(pane.panels[1].listing.as_ref().unwrap().directory, a);
        })
    });
}

/// The file workspace and the file system retain manual navigation and ongoing requests; internal documents do not use the hidden follow switch for borrowing.
///
/// @author kongweiguang
#[gpui_kit::test]
fn file_workspace_activation_preserves_browser_with_either_follow_setting(
    app: &mut TestAppContext,
) {
    for (enabled, local) in [(false, false), (true, false), (false, true), (true, true)] {
        let host = HostId::new();
        let endpoint = |path: &str| {
            if local {
                FileEndpoint::Local {
                    path: std::path::PathBuf::from(format!("C:/work/{path}")),
                }
            } else {
                support::remote_endpoint(&host, &format!("/srv/{path}"))
            }
        };
        let a = endpoint("a");
        let b = endpoint("b");
        let manual = endpoint("manual");
        let fixture = fixture(app, a.clone());
        app.update(|cx| {
            fixture.pane.update(cx, |pane, cx| {
                pane.follow_terminal_directory = enabled;
                let workspace_id = TabId::new();
                pane.set_file_workspace_target(workspace_id.clone(), a.clone(), None, cx);
                pane.open_endpoint_on_side(1, manual.clone(), cx);
                pane.set_file_workspace_target(workspace_id.clone(), a, None, cx);
                assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&manual));
                let token = pane.panels[1]
                    .root_request_cancellation
                    .as_ref()
                    .unwrap()
                    .cancellation
                    .clone();
                let generation = pane.panels[1].generation;
                pane.set_file_workspace_target(workspace_id, b, None, cx);
                assert!(!token.is_cancelled());
                assert_eq!(pane.panels[1].generation, generation);
                assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&manual));
                assert!(pane.current_terminal_binding.is_none());
            })
        });
    }
}

/// The rapid return to the displayed directory also requires replacing the ongoing reads; otherwise, the slow success of B will overwrite the final result of A.
///
/// @author kongweiguang
#[gpui_kit::test]
fn returning_to_committed_directory_supersedes_in_flight_follow(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let b = support::remote_endpoint(&host, "/srv/中文 dir");
    let fixture = fixture(app, a.clone());
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(
                Some(b.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            let generation_b = pane.panels[1].generation;
            let token_b = pane.panels[1]
                .root_request_cancellation
                .as_ref()
                .unwrap()
                .cancellation
                .clone();
            pane.set_current_terminal_target(
                Some(a.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            assert!(token_b.is_cancelled());
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&a));
            assert!(!finish_panel_load_request(
                pane.panels[1].generation,
                generation_b,
                &mut pane.panels[1].requested_endpoint,
                &b,
            ));
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&a));
            let generation_a = pane.panels[1].generation;
            pane.set_current_terminal_target(
                Some(a.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            assert_eq!(
                pane.panels[1].generation, generation_a,
                "相同快照不能反复重启慢读取"
            );
        })
    });
}

/// To disable automatic follow, it is necessary to revoke the provider and postback credentials. The displayed list can still be navigated normally.
///
/// @author kongweiguang
#[gpui_kit::test]
fn disabling_follow_cancels_only_its_pending_navigation(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let b = support::remote_endpoint(&host, "/srv/b");
    let fixture = fixture(app, a.clone());
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(
                Some(b.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            let generation = pane.panels[1].generation;
            let token = pane.panels[1]
                .root_request_cancellation
                .as_ref()
                .unwrap()
                .cancellation
                .clone();
            pane.set_follow_terminal_directory(false, cx);
            assert!(token.is_cancelled());
            assert!(!pane.panels[1].loading);
            assert_eq!(pane.panels[1].endpoint, a);
            assert_eq!(pane.panels[1].listing.as_ref().unwrap().directory, a);
            assert!(!finish_panel_load_request(
                pane.panels[1].generation,
                generation,
                &mut pane.panels[1].requested_endpoint,
                &b,
            ));
            assert!(pane.panels[1].directory_error.is_none());
            pane.set_follow_terminal_directory(true, cx);
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&b));
        })
    });
}

/// After the user takes control of navigation, their eligibility to cancel is immediately transferred; closing follow-up cannot terminate the directory reading that the user just submitted.
///
/// @author kongweiguang
#[gpui_kit::test]
fn manual_navigation_survives_disabling_follow(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let b = support::remote_endpoint(&host, "/srv/b");
    let manual = support::remote_endpoint(&host, "/srv/manual");
    let fixture = fixture(app, a);
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(
                Some(b),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            pane.open_endpoint_on_side(1, manual.clone(), cx);
            let generation = pane.panels[1].generation;
            let token = pane.panels[1]
                .root_request_cancellation
                .as_ref()
                .unwrap()
                .cancellation
                .clone();
            pane.set_follow_terminal_directory(false, cx);
            assert!(!token.is_cancelled());
            assert_eq!(pane.panels[1].generation, generation);
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&manual));
        })
    });
}

/// During the shutdown period, only the candidate directories are updated. When the process is restarted, all old manual navigation data will be replaced with the latest candidates.
///
/// @author kongweiguang
#[gpui_kit::test]
fn enabling_follow_uses_latest_target_even_when_old_listing_matches(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let manual = support::remote_endpoint(&host, "/srv/manual");
    let fixture = fixture(app, a.clone());
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.open_endpoint_on_side(1, manual.clone(), cx);
            let token = pane.panels[1]
                .root_request_cancellation
                .as_ref()
                .unwrap()
                .cancellation
                .clone();
            pane.set_current_terminal_target(
                Some(a.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&manual));
            pane.set_follow_terminal_directory(true, cx);
            assert!(token.is_cancelled());
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&a));
        })
    });
}

/// If the target becomes invalid, the old list will be cleared immediately, and reading will be canceled. After resuming communication with the host, reading will be resumed again. Old data from the terminated terminal will not be accepted.
///
/// @author kongweiguang
#[gpui_kit::test]
fn unavailable_target_cancels_follow_and_recovery_rebinds(app: &mut TestAppContext) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let b = support::remote_endpoint(&host, "/srv/b");
    let fixture = fixture(app, a);
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            let binding = pane
                .current_terminal_binding
                .clone()
                .expect("fixture has a trusted terminal binding");
            pane.set_follow_terminal_directory(true, cx);
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding.clone()), cx);
            let token = pane.panels[1]
                .root_request_cancellation
                .as_ref()
                .unwrap()
                .cancellation
                .clone();
            pane.set_current_terminal_target(None, None, pane.current_terminal_binding.clone(), cx);
            assert!(token.is_cancelled());
            assert!(pane.panels[1].listing.is_none());
            assert!(pane.current_terminal_endpoint.is_none());
            assert!(!pane.compact_target_is_available());
            pane.set_current_terminal_target(Some(b.clone()), None, Some(binding), cx);
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&b));
            assert!(pane.compact_target_is_available());
        })
    });
}

/// In the case of failure, no retry storm occurs within the same snapshot. Users only need to close and reopen the directory once to trigger retries.
///
/// @author kongweiguang
#[gpui_kit::test]
fn failed_follow_waits_for_explicit_retry_and_toggle_can_retry_same_directory(
    app: &mut TestAppContext,
) {
    let host = HostId::new();
    let a = support::remote_endpoint(&host, "/srv/a");
    let fixture = fixture(app, a.clone());
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.follow_terminal_directory = true;
            pane.panels[1].failed_directory = Some(a.clone());
            pane.panels[1].directory_error = Some("connection lost".to_owned());
            let generation = pane.panels[1].generation;
            pane.set_current_terminal_target(
                Some(a.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            assert_eq!(pane.panels[1].generation, generation);
            assert!(pane.panels[1].directory_error.is_some());
            pane.set_follow_terminal_directory(false, cx);
            pane.set_follow_terminal_directory(true, cx);
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&a));
            assert!(pane.panels[1].directory_error.is_none());
            assert!(pane.panels[1].loading);
        })
    });
}

/// Even if the follow-up feature is disabled, it is still necessary to bind a new file system to the new host. The list of previous servers cannot be continued to be displayed.
///
/// @author kongweiguang
#[gpui_kit::test]
fn switching_hosts_binds_new_host_while_follow_is_off(app: &mut TestAppContext) {
    let a = support::remote_endpoint(&HostId::new(), "/srv/a");
    let b = support::remote_endpoint(&HostId::new(), "/srv/b");
    let fixture = fixture(app, a);
    app.update(|cx| {
        fixture.pane.update(cx, |pane, cx| {
            pane.set_current_terminal_target(
                Some(b.clone()),
                None,
                pane.current_terminal_binding.clone(),
                cx,
            );
            assert!(!pane.follow_terminal_directory);
            assert_eq!(pane.panels[1].endpoint, b);
            assert!(pane.panels[1].listing.is_none());
            assert_eq!(pane.panels[1].requested_endpoint.as_ref(), Some(&b));
        })
    });
}
