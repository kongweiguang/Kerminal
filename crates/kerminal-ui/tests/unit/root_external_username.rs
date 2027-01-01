//! After the external username connection fails, the production input and retry processes will continue.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::platform::external_launch::{
    ExternalLaunchRequest, ExternalLaunchSource, ExternalTargetDraft,
};

/// Read common accounts from the snapshot of actual modal accessibility, to avoid directly modifying the owner status after a successful test, which could lead to loss of input data.
/// @author kongweiguang
fn username_snapshot(
    visual: &mut VisualTestContext,
) -> gpui_kit::base::test_support::ElementSnapshot {
    visual.run_until_parked();
    visual.update(|window, app| {
        window.draw(app).clear(app);
        let id: gpui_kit::ElementId = "connections-external-username".into();
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter(|node| node.path().contains(&id) && node.value().is_some())
            .min_by_key(|node| node.path().len())
            .expect("username input is mounted")
    })
}

/// The password prompt also displays progress and failures on the root prompt-only card. After
/// cancellation, any special messages must be cleared to prevent the next request from inheriting
/// the previous errors.
/// @author kongweiguang
#[gpui_kit::test]
fn external_password_prompt_shows_progress_and_failure_inside_card(app: &mut TestAppContext) {
    let (runtime, root, _, temporary, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    let mut target = routed_target(temporary, "external:password-prompt-status");
    target.authentication_required = true;
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let panel = root.connections_panel.as_ref().unwrap().clone();
            panel.update(cx, |panel, cx| {
                panel.request_external_target(target, cx);
                assert!(
                    panel.root_confirmation_active(),
                    "request must open the password prompt synchronously; state={:?}",
                    panel.debug_external_prompt_state()
                );
                panel.focus_root_confirmation(window, cx);
            });
        });
    });
    settle(&runtime, visual);
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let panel = root.connections_panel.as_ref().unwrap().clone();
            panel.update(cx, |panel, cx| {
                assert!(
                    panel.root_confirmation_active(),
                    "password prompt must be mounted in the root overlay; state={:?}",
                    panel.debug_external_prompt_state()
                );
                panel.seed_external_password_for_test("secret-pass", window, cx);
                panel.submit_external_password_for_test(window, cx);
                assert!(
                    panel.external_authenticating_for_test(),
                    "password input is disabled while authenticating"
                );
                let (message, is_error) = panel
                    .external_prompt_message()
                    .expect("password progress must be visible inside the prompt card");
                assert!(!is_error);
                assert!(!message.is_empty(), "message={message}");
            });
        });
    });
    settle(&runtime, visual);
    visual.update(|_, cx| {
        let panel = root.read(cx).connections_panel.as_ref().unwrap().read(cx);
        assert!(
            panel.root_confirmation_active(),
            "failed password prompt stays open"
        );
        assert!(!panel.external_authenticating_for_test());
        let (message, is_error) = panel
            .external_prompt_message()
            .expect("password failure must be visible inside the prompt card");
        assert!(is_error);
        assert!(!message.is_empty());
    });
    click_root_button(visual, "connections-external-password-cancel");
    settle(&runtime, visual);
    visual.update(|_, cx| {
        let panel = root.read(cx).connections_panel.as_ref().unwrap().read(cx);
        assert!(!panel.root_confirmation_active());
        assert!(panel.external_prompt_message().is_none());
    });
}

/// If the temporary target registration fails, the account will be retained for direct retrying;
/// otherwise, the request will be canceled and the modal will be released. Inputs during submission
/// are frozen through real-time verification, to avoid relying on disabled snapshot properties that
/// do not inherit from text nodes.
/// @author kongweiguang
#[gpui_kit::test]
fn external_username_failure_preserves_input_for_retry(app: &mut TestAppContext) {
    let (runtime, root, sessions, _, visual) = fixture(app);
    settle(&runtime, visual);
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    visual.update(|window, app| {
        root.update(app, |root, cx| {
            let panel = root.connections_panel.as_ref().unwrap().clone();
            panel.update(cx, |panel, cx| {
                panel.request_external_username(
                    ExternalLaunchRequest {
                        source: ExternalLaunchSource::Kerminal,
                        target: ExternalTargetDraft {
                            protocol: RemoteProtocol::Ssh,
                            host: "example.invalid".into(),
                            port: 22,
                            username: None,
                            jump_hosts: Vec::new(),
                        },
                        intent: ExternalLaunchIntent::SshTerminal {
                            remote_command: Vec::new(),
                        },
                        display_name: None,
                        identity_file: None,
                        open_sftp_after_connect: false,
                    },
                    cx,
                );
                panel.focus_root_confirmation(window, cx);
            });
        });
    });
    settle(&runtime, visual);
    let input = username_snapshot(visual);
    visual.simulate_click(input.bounds().center(), Default::default());
    visual.simulate_input("operator");
    assert_eq!(username_snapshot(visual).value(), Some("operator"));
    for _ in 0..2 {
        // Directly call the production submission interface, and read the dedicated progress fields during the same frame. This helps prevent the test pump from missing the “submitting” state at that moment.
        visual.update(|window, app| {
            root.update(app, |root, cx| {
                let panel = root.connections_panel.as_ref().unwrap().clone();
                panel.update(cx, |panel, cx| {
                    panel.submit_external_username_for_test(window, cx);
                    let (message, is_error) = panel
                        .external_prompt_message()
                        .expect("submitting status must be visible inside the prompt card");
                    assert!(
                        !is_error,
                        "in-flight message must not look like an error: {message}"
                    );
                    assert!(!message.is_empty(), "message={message}");
                });
            });
        });
        let pending = username_snapshot(visual);
        assert_eq!(pending.value(), Some("operator"));
        visual.simulate_input("ignored-while-submitting");
        assert_eq!(
            username_snapshot(visual).value(),
            Some("operator"),
            "submitted account is frozen"
        );
        settle(&runtime, visual);
        let input = username_snapshot(visual);
        assert_eq!(input.value(), Some("operator"));
        assert_ne!(input.disabled(), Some(true), "failure permits editing");
        visual.update(|_, cx| {
            let panel = root.read(cx).connections_panel.as_ref().unwrap().read(cx);
            assert!(panel.root_confirmation_active(), "failed prompt stays open");
            let (message, is_error) = panel
                .external_prompt_message()
                .expect("failure reason must be visible inside the prompt card");
            assert!(is_error);
            assert!(!message.is_empty());
        });
        assert!(sessions.creates.lock().unwrap().is_empty());
    }
    click_root_button(visual, "connections-external-username-cancel");
    settle(&runtime, visual);
    visual.update(|_, cx| {
        let panel = root.read(cx).connections_panel.as_ref().unwrap().read(cx);
        assert!(!panel.root_confirmation_active());
        assert!(
            panel.external_prompt_message().is_none(),
            "cancel must clear the prompt-only message"
        );
    });
}
