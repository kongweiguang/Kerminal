//! The production form for the gate and fields related to protocol return, nested confirmation, and regression.
//!
//! @author kongweiguang

use gpui_kit::Focusable as _;
use kerminal_domain::connections::SshAuthentication;

use super::super::super::local_hosts::LocalHostEditorSection;
use super::*;

/// Short forms do not have a scrollable area. When switched to the long classification mode, the content still remains in the same text viewport, with any overflow content being displayed there.
/// @author kongweiguang
#[gpui_kit::test]
fn host_editor_scroll_range_follows_the_visible_form(app: &mut TestAppContext) {
    use gpui_kit::{px, size};

    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    visual.simulate_resize(size(px(800.), px(600.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Rdp, window, cx);
        panel.select_editor_section(HostEditorSection::Display, window, cx);
    });
    visual.update(|_, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        assert_eq!(editor.scroll_handle.max_offset().y, px(0.), "RDP 显示");
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Ssh, window, cx);
        panel.set_authentication_mode(HostAuthenticationMode::PrivateKey, window, cx);
    });
    visual.update(|_, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        assert!(editor.scroll_handle.max_offset().y > px(0.), "SSH 私钥表单");
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx);
    });
    visual.update(|_, app| {
        let editor = panel.read(app).local_hosts.editor.as_ref().unwrap();
        assert_eq!(editor.scroll_handle.max_offset().y, px(0.), "本地常规");
    });
}

/// Use the actual control boundaries to check whether the port alignment matches the narrow window width. This ensures that even if there are errors in the fields, the form will not be distorted.
/// @author kongweiguang
#[gpui_kit::test]
fn endpoint_port_aligns_with_general_fields_in_wide_and_compact_editors(app: &mut TestAppContext) {
    use crate::features::connections::form::{HostEditorField, HostEditorValidationIssue};
    use gpui_kit::{ElementId, px, size};

    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    for width in [1360., 800., 520.] {
        visual.simulate_resize(size(px(width), px(800.)));
        for protocol in [
            RemoteProtocol::Ssh,
            RemoteProtocol::Sftp,
            RemoteProtocol::Rdp,
            RemoteProtocol::Telnet,
        ] {
            update_panel(&panel, visual, |panel, window, cx| {
                panel.create_host_with_protocol(protocol, window, cx);
            });
            let bounds = |visual: &mut VisualTestContext, identity: &'static str| {
                visual.update(|window, _| {
                    gpui_kit::base::test_support::find(window, &[], &ElementId::from(identity))
                        .expect("常规页必须渲染真实输入框")
                        .bounds()
                })
            };
            let name = bounds(visual, "connections-editor-name-input");
            let port = bounds(visual, "connections-editor-port-input");
            let group = visual
                .debug_bounds("connections-editor-create-group")
                .expect("分组行必须保留新建按钮");
            assert_eq!(port.right(), name.right(), "{protocol:?} at {width}");
            assert_eq!(group.right(), name.right(), "{protocol:?} at {width}");
            assert_eq!(group.size.width, name.size.height);
            assert_eq!(group.size.height, name.size.height);
            if width == 800. {
                let page = visual.debug_bounds("connections-editor-viewport").unwrap();
                assert!(page.right() - name.right() <= px(72.), "{name:?} {page:?}");
            }

            update_panel(&panel, visual, |panel, _, cx| {
                panel.editor.as_mut().unwrap().validation_issue = Some(HostEditorValidationIssue {
                    field: HostEditorField::Port,
                    section: HostEditorSection::Properties,
                    message: "请输入有效的端口。".to_owned(),
                });
                cx.notify();
            });
            assert_eq!(bounds(visual, "connections-editor-port-input"), port);
        }
    }
}

/// The “Private Key File” button and the “Paste Input” field should be positioned along the right edge of the regular fields. The error details section cannot be compressed further.
/// @author kongweiguang
#[gpui_kit::test]
fn private_key_inputs_share_the_general_field_right_edge(app: &mut TestAppContext) {
    use crate::features::connections::form::{
        HostEditorField, HostEditorValidationIssue, PrivateKeyInputMode,
    };
    use gpui_kit::{ElementId, px, size};

    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    for width in [1360., 800.] {
        visual.simulate_resize(size(px(width), px(900.)));
        update_panel(&panel, visual, |panel, window, cx| {
            panel.begin_create_host(window, cx);
            panel.set_authentication_mode(HostAuthenticationMode::PrivateKey, window, cx);
        });
        visual.update(|window, _| {
            let name = gpui_kit::base::test_support::find(
                window,
                &[],
                &ElementId::from("connections-editor-name-input"),
            )
            .expect("常规页必须渲染名称输入框");
            let picker = gpui_kit::base::test_support::find(
                window,
                &[],
                &ElementId::from("host-path-picker-PrivateKey"),
            )
            .expect("文件来源应显示路径选择按钮");
            assert_eq!(picker.bounds().right(), name.bounds().right(), "{width}");
        });

        update_panel(&panel, visual, |panel, window, cx| {
            let editor = panel.editor.as_mut().unwrap();
            editor.select_private_key_input_mode(PrivateKeyInputMode::Paste, window, cx);
            editor.validation_issue = Some(HostEditorValidationIssue {
                field: HostEditorField::PrivateKey,
                section: HostEditorSection::Properties,
                message: "请填写私钥内容。".to_owned(),
            });
            cx.notify();
        });
        visual.update(|window, app| {
            let editor = panel.read(app).editor.as_ref().unwrap();
            let key_right = editor.inputs.private_key.read(app).input_bounds().right();
            assert_eq!(
                key_right,
                editor.inputs.name.read(app).input_bounds().right()
            );
            let details = gpui_kit::base::test_support::find(
                window,
                &[],
                &ElementId::from(format!(
                    "connections-validation-{}-details",
                    HostEditorField::PrivateKey as usize
                )),
            )
            .expect("私钥错误应保留详情入口");
            assert!(details.bounds().left() >= key_right);
        });
    }
}

/// The category entry for narrow windows should be accessible via the pointer and keyboard selection, and the focus should be moved to the field that is actually being rendered.
/// @author kongweiguang
#[gpui_kit::test]
fn compact_section_pickers_support_pointer_and_keyboard(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(800.), gpui_kit::px(600.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Rdp, window, cx);
    });
    let remote_picker = visual
        .debug_bounds("connections-editor-section-picker")
        .unwrap();
    visual.simulate_click(remote_picker.center(), Default::default());
    draw(visual);
    // In gpui-component 1.2.0, when the dropdown menu is opened, the first option automatically gets highlighted. If the user selects another option, the second option will be displayed immediately.
    visual.simulate_keystrokes("down enter");
    draw(visual);
    visual.update(|_, app| {
        assert_eq!(
            panel.read(app).editor.as_ref().unwrap().section,
            HostEditorSection::Display
        );
    });

    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_local_host_editor(window, cx);
    });
    pump_runtime(&runtime, visual);
    let local_picker = visual
        .debug_bounds("connections-local-editor-section-picker")
        .unwrap();
    assert_eq!(local_picker, remote_picker);
    visual.simulate_click(local_picker.center(), Default::default());
    draw(visual);
    visual.simulate_keystrokes("down enter");
    draw(visual);
    visual.update(|window, app| {
        let local = panel.read(app).local_hosts.editor.as_ref().unwrap();
        assert_eq!(local.section, LocalHostEditorSection::Terminal);
        assert!(local.args.read(app).focus_handle(app).is_focused(window));
    });

    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Telnet, window, cx);
    });
    assert!(
        visual
            .debug_bounds("connections-editor-section-heading")
            .is_some()
    );
    assert!(
        visual
            .debug_bounds("connections-editor-section-picker")
            .is_none()
    );
}

/// The placeholder text comes from the same set of neutral prompts. Protocol switching or language refresh should not falsely report empty credentials as saved.
/// @author kongweiguang
#[gpui_kit::test]
fn new_credential_placeholders_remain_accurate_when_switching_protocols(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
        for protocol in [
            RemoteProtocol::Ssh,
            RemoteProtocol::Sftp,
            RemoteProtocol::Ssh,
        ] {
            panel.set_protocol(protocol, window, cx);
            panel.add_jump(window, cx);
            let editor = panel.editor.as_ref().unwrap();
            editor.refresh_locale(window, cx);
            assert!(editor.inputs.secret.read(cx).value().is_empty());
            for (state, placeholder) in [
                (
                    &editor.inputs.secret,
                    crate::locale::text("输入密码", "Enter password"),
                ),
                (
                    &editor.inputs.proxy_password,
                    crate::locale::text("输入代理密码", "Enter proxy password"),
                ),
                (
                    &editor.jumps[0].secret,
                    crate::locale::text("输入跳板密码", "Enter jump host password"),
                ),
            ] {
                assert_eq!(state.read(cx).presentation().placeholder(), &placeholder);
            }
        }
    });
}

/// The two pages on the local side should share the same title position as those on the remote side. When switching between categories, the starting point of the first line and the fixed footer should remain unchanged.
/// @author kongweiguang
#[gpui_kit::test]
fn local_and_remote_share_section_heading_and_footer_geometry(app: &mut TestAppContext) {
    let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1360.), gpui_kit::px(900.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    let heading = "connections-editor-section-heading";
    let remote_heading = visual.debug_bounds(heading).expect("远端分类标题应可见");
    let remote_save = visual.debug_bounds("connections-editor-save").unwrap();
    let remote_cancel = visual
        .debug_bounds("connections-editor-footer-cancel")
        .unwrap();
    assert_eq!(remote_cancel.size, remote_save.size);

    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_local_host_editor(window, cx);
    });
    pump_runtime(&runtime, visual);
    let local_save = visual
        .debug_bounds("connections-local-editor-save")
        .unwrap();
    let local_cancel = visual
        .debug_bounds("connections-local-editor-cancel")
        .unwrap();
    assert_eq!(local_save, remote_save);
    assert_eq!(local_cancel.size, remote_cancel.size);
    assert_eq!(visual.debug_bounds(heading), Some(remote_heading));

    let terminal = visual
        .debug_bounds("connections-local-editor-section-Terminal")
        .unwrap();
    visual.simulate_click(terminal.center(), Default::default());
    draw(visual);
    visual.update(|_, app| {
        assert_eq!(
            panel.read(app).local_hosts.editor.as_ref().unwrap().section,
            LocalHostEditorSection::Terminal
        );
    });
    assert_eq!(visual.debug_bounds(heading), Some(remote_heading));
    assert_eq!(
        visual.debug_bounds("connections-local-editor-save"),
        Some(local_save)
    );
}

/// Five remote protocols share the same tagging mechanism. Whether it involves commas, quotes, or empty tags, they all need to remain in the same array after renaming.
/// @author kongweiguang
#[gpui_kit::test]
fn rename_preserves_tags_with_commas_in_all_remote_protocols(app: &mut TestAppContext) {
    use kerminal_domain::sessions::SerialSessionTarget;
    for protocol in [
        RemoteProtocol::Ssh,
        RemoteProtocol::Sftp,
        RemoteProtocol::Rdp,
        RemoteProtocol::Telnet,
        RemoteProtocol::Serial,
    ] {
        let mut host = existing_host();
        host.protocol = protocol;
        host.tags = vec![
            "ops,prod".to_owned(),
            "\"quoted\"".to_owned(),
            String::new(),
        ];
        host.authentication_mode = HostAuthenticationMode::Agent;
        host.authentication = None;
        if protocol == RemoteProtocol::Serial {
            host.endpoint.host = "COM1".to_owned();
            host.endpoint.port = 0;
            host.endpoint.username.clear();
            host.serial = Some(SerialSessionTarget::new("COM1".into()));
        }
        let id = host.id.clone();
        let tags = host.tags.clone();
        let (_runtime, panel, visual) = fixture(app, vec![host], Vec::new());
        update_panel(&panel, visual, |panel, window, cx| {
            panel.edit_host(&id, window, cx);
            let editor = panel.editor.as_ref().unwrap();
            editor
                .inputs
                .name
                .update(cx, |input, cx| input.replace_all("renamed", window, cx));
            assert_eq!(editor.to_draft(&panel.groups, cx).unwrap().tags, tags);
            editor.inputs.tags.update(cx, |input, cx| {
                input.replace_all("\"unfinished", window, cx)
            });
            panel.save_editor(window, cx);
            assert!(!panel.saving);
            assert_eq!(
                panel
                    .editor
                    .as_ref()
                    .unwrap()
                    .validation_issue
                    .as_ref()
                    .unwrap()
                    .field,
                super::super::super::form::HostEditorField::Tags
            );
        });
    }
}

/// After expanding the proxy, directly determine the readable width of the actual input box and its vertical separation, to prevent wide windows from having only the control borders visible.
/// @author kongweiguang
#[gpui_kit::test]
fn enabled_proxy_fields_remain_readable_in_wide_and_narrow_editors(app: &mut TestAppContext) {
    use gpui_kit::{ElementId, px, size};

    for (width, height) in [(1360., 900.), (800., 600.)] {
        for protocol in [RemoteProtocol::Ssh, RemoteProtocol::Sftp] {
            let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
            visual.simulate_resize(size(px(width), px(height)));
            update_panel(&panel, visual, |panel, window, cx| {
                panel.create_host_with_protocol(protocol, window, cx);
                panel.select_editor_section(HostEditorSection::Proxy, window, cx);
                let editor = panel.editor.as_mut().unwrap();
                editor.proxy_enabled = true;
                editor.inputs.proxy_port.update(cx, |input, cx| {
                    input.set_value("1080", window, cx);
                });
                editor.inputs.proxy_username.update(cx, |input, cx| {
                    input.set_value("proxy-user", window, cx);
                });
                cx.notify();
            });
            let (port, username) = visual.update(|window, _| {
                let snapshots = gpui_kit::base::test_support::snapshots(window);
                let bounds = |identity: &'static str| {
                    snapshots
                        .iter()
                        .find(|item| {
                            item.path()
                                .iter()
                                .any(|id| id == &ElementId::from(identity))
                        })
                        .expect("展开代理必须渲染实际端口和用户名输入框")
                        .bounds()
                };
                (
                    bounds("connections-proxy-port-input"),
                    bounds("connections-proxy-username-input"),
                )
            });
            assert!(port.size.width >= px(128.), "端口需完整容纳数值：{port:?}");
            assert!(
                username.size.width >= px(240.),
                "用户名需具有可读宽度：{username:?}"
            );
            assert!(port.origin.y + port.size.height <= username.origin.y);
            let body = visual.debug_bounds("connections-editor-viewport").unwrap();
            assert!(username.origin.x + username.size.width <= body.origin.x + body.size.width);
        }
    }
}

/// For real sources, it is necessary to unmount another entry point, clear any conflicting materials, and shift the focus to the visible input. The appearance cannot be changed alone.
/// @author kongweiguang
#[gpui_kit::test]
fn private_key_source_radios_keep_one_input_and_transfer_focus(app: &mut TestAppContext) {
    use crate::features::connections::form::PrivateKeyInputMode;

    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
        panel.set_authentication_mode(HostAuthenticationMode::PrivateKey, window, cx);
        panel
            .editor
            .as_ref()
            .unwrap()
            .inputs
            .key_path
            .update(cx, |input, cx| {
                input.replace_all("fixture-key", window, cx);
            });
    });
    for (label, mode) in [
        (
            crate::locale::text("粘贴内容", "Pasted key"),
            PrivateKeyInputMode::Paste,
        ),
        (
            crate::locale::text("文件", "File"),
            PrivateKeyInputMode::File,
        ),
    ] {
        let bounds = visual.update(|window, _| {
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .find(|item| item.label() == Some(label.as_ref()))
                .expect("私钥来源应由真实单选控件呈现")
                .bounds()
        });
        visual.simulate_click(bounds.center(), Default::default());
        draw(visual);
        visual.update(|window, app| {
            let editor = panel.read(app).editor.as_ref().unwrap();
            assert_eq!(editor.private_key_input_mode, mode);
            assert!(editor.private_key_focus_handle(app).is_focused(window));
            assert!(editor.inputs.key_path.read(app).value().is_empty());
            assert!(editor.inputs.private_key.read(app).value().is_empty());
        });
        if mode == PrivateKeyInputMode::Paste {
            update_panel(&panel, visual, |panel, window, cx| {
                panel
                    .editor
                    .as_ref()
                    .unwrap()
                    .inputs
                    .private_key
                    .update(cx, |input, cx| {
                        input.set_value("fixture private key body", window, cx);
                    });
                panel.set_authentication_mode(HostAuthenticationMode::Password, window, cx);
                panel.set_authentication_mode(HostAuthenticationMode::PrivateKey, window, cx);
                assert!(
                    panel
                        .editor
                        .as_ref()
                        .unwrap()
                        .private_key_focus_handle(cx)
                        .is_focused(window),
                    "恢复私钥认证时必须聚焦可见的粘贴输入"
                );
            });
        }
    }
}

/// The default mode for creating a new entry is still password mode. After selecting “No
/// Authentication” from the dropdown menu, a description is displayed, while the need to enter
/// secrets is omitted. Both saving a draft and storing credentials do not generate any secret
/// fields.
/// @author kongweiguang
#[gpui_kit::test]
fn no_auth_picker_renders_hint_and_produces_no_credential_changes(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(1400.)));
    visual.update(|window, _| window.activate_window());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    let password_bounds = visual.update(|window, app| {
        assert_eq!(
            panel
                .read(app)
                .editor
                .as_ref()
                .expect("editor remains open")
                .authentication_mode,
            HostAuthenticationMode::Password,
            "new SSH drafts keep password as the default"
        );
        let picker_label = crate::locale::text("认证方式", "Authentication method");
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|item| item.label() == Some(picker_label.as_ref()))
            .expect("authentication picker is rendered")
            .bounds()
    });
    visual.simulate_click(password_bounds.center(), Default::default());
    draw(visual);
    let no_auth_bounds = visual.update(|window, _| {
        let no_auth_label = crate::locale::text("无认证", "No Auth");
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .find(|item| item.label() == Some(no_auth_label.as_ref()))
            .expect("no-auth option is present in authentication picker")
            .bounds()
    });
    visual.simulate_click(no_auth_bounds.center(), Default::default());
    draw(visual);
    update_panel(&panel, visual, |panel, window, cx| {
        let editor = panel.editor.as_mut().expect("editor remains open");
        assert_eq!(editor.authentication_mode, HostAuthenticationMode::NoAuth);
        assert!(panel.editor_fields_focus.is_focused(window));
        let draft = editor.to_draft(&[], cx).expect("no-auth draft is valid");
        assert_eq!(draft.authentication_mode, HostAuthenticationMode::NoAuth);
        assert_eq!(draft.authentication, Some(SshAuthentication::NoAuth));
        assert!(editor.credential_changes(cx).is_empty());
    });
    visual.update(|window, _| {
        let hint = crate::locale::text(
            "先尝试无认证登录，服务器支持密码认证时将尝试一次空密码。",
            "Tries authentication without credentials first, then falls back to an empty password once if the server accepts password auth.",
        );
        let texts = gpui_kit::base::test_support::texts(window);
        assert!(
            texts
                .iter()
                .any(|snapshot| snapshot.text() == hint.as_ref() && snapshot.visible()),
            "no-auth hint must be visible in the credential area"
        );
        let secret_placeholder = crate::locale::text("输入密码", "Enter password");
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .all(|snapshot| snapshot.placeholder() != Some(secret_placeholder.as_ref())),
            "secret input is hidden in no-auth mode"
        );
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.set_authentication_mode(HostAuthenticationMode::Password, window, cx);
    });
    close_clean_editor(&panel, visual);
}

/// Saved unauthenticated hosts, as well as copied and formatted draft configurations, do not result in any changes to credentials.
/// @author kongweiguang
#[gpui_kit::test]
fn no_auth_saved_host_and_jump_copy_without_credential_changes(app: &mut TestAppContext) {
    use kerminal_application::connections::management::ManagedJumpHost;

    let mut host = existing_host();
    host.authentication_mode = HostAuthenticationMode::NoAuth;
    host.authentication = Some(SshAuthentication::NoAuth);
    host.route.jump_hosts = vec![ManagedJumpHost {
        name: "no-auth-jump".into(),
        endpoint: HostEndpoint {
            host: "jump.example.test".into(),
            port: 22,
            username: "jumper".into(),
        },
        authentication: Some(SshAuthentication::NoAuth),
        authentication_mode: HostAuthenticationMode::NoAuth,
    }];
    let id = host.id.clone();
    let (_runtime, panel, visual) = fixture(app, vec![host], Vec::new());
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1200.), gpui_kit::px(1400.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&id, window, cx);
        panel.select_editor_section(HostEditorSection::JumpHosts, window, cx);
    });
    update_panel(&panel, visual, |panel, _, cx| {
        let editor = panel.editor.as_mut().expect("saved host editor");
        assert_eq!(editor.authentication_mode, HostAuthenticationMode::NoAuth);
        assert!(!editor.is_dirty(cx));
        let draft = editor.to_draft(&[], cx).expect("no-auth saved draft");
        assert_eq!(draft.authentication_mode, HostAuthenticationMode::NoAuth);
        assert_eq!(draft.authentication, Some(SshAuthentication::NoAuth));
        assert_eq!(draft.route.jump_hosts.len(), 1);
        assert_eq!(
            draft.route.jump_hosts[0].authentication,
            Some(SshAuthentication::NoAuth)
        );
        assert_eq!(
            draft.route.jump_hosts[0].authentication_mode,
            HostAuthenticationMode::NoAuth
        );
        assert!(editor.credential_changes(cx).is_empty());
    });
    visual.update(|window, _| {
        let hint = crate::locale::text(
            "先尝试无认证登录，服务器支持密码认证时将尝试一次空密码。",
            "Tries authentication without credentials first, then falls back to an empty password once if the server accepts password auth.",
        );
        let texts = gpui_kit::base::test_support::texts(window);
        assert!(
            texts
                .iter()
                .any(|snapshot| snapshot.text() == hint.as_ref() && snapshot.visible()),
            "jump no-auth mode shows the same secondary hint"
        );
    });
    close_clean_editor(&panel, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.duplicate_saved_host(&id, window, cx);
    });
    update_panel(&panel, visual, |panel, _, cx| {
        let editor = panel.editor.as_mut().expect("copy editor");
        assert!(editor.original.is_none());
        assert_eq!(editor.authentication_mode, HostAuthenticationMode::NoAuth);
        let draft = editor.to_draft(&[], cx).expect("copied no-auth draft");
        assert_eq!(draft.authentication, Some(SshAuthentication::NoAuth));
        assert_eq!(
            draft.route.jump_hosts[0].authentication,
            Some(SshAuthentication::NoAuth)
        );
        assert!(editor.credential_changes(cx).is_empty());
    });
    close_clean_editor(&panel, visual);
}

/// Historical configurations can retain both the path and the actual content of the file. However, the source information must remain consistent with the rules that prioritize using the Vault during runtime operations. Additionally, the old values should not be overwritten.
/// @author kongweiguang
#[gpui_kit::test]
fn saved_private_key_source_matches_vault_priority(app: &mut TestAppContext) {
    use crate::features::connections::form::PrivateKeyInputMode;
    use kerminal_domain::connections::{CredentialRef, SshAuthentication};

    let mut host = existing_host();
    host.authentication_mode = HostAuthenticationMode::PrivateKey;
    host.authentication = Some(SshAuthentication::PrivateKey {
        path: Some("historical-key".into()),
        secret: Some(CredentialRef::new("saved-private-key").unwrap()),
        passphrase: None,
    });
    let id = host.id.clone();
    let (_runtime, panel, visual) = fixture(app, vec![host], Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&id, window, cx);
        let editor = panel.editor.as_mut().unwrap();
        assert_eq!(editor.private_key_input_mode, PrivateKeyInputMode::Paste);
        assert!(!editor.is_dirty(cx));
        assert!(editor.credential_changes(cx).is_empty());
        editor.select_private_key_input_mode(PrivateKeyInputMode::File, window, cx);
        assert!(editor.private_key_file_source);
        assert!(editor.is_dirty(cx), "明确选择文件才替换 Vault 来源");
    });
}

/// The re-election of the “jump file” requires simultaneous changes to both the detection draft and Vault operations. Actions such as clearing, canceling, and rearranging still maintain the same ownership of the credential.
/// @author kongweiguang
#[gpui_kit::test]
fn jump_key_file_replacement_and_reorder_use_the_current_credential_slot(app: &mut TestAppContext) {
    use kerminal_application::connections::management::{
        HostCredentialChange, HostCredentialSlot, ManagedJumpHost,
    };
    use kerminal_domain::connections::{CredentialRef, SshAuthentication};

    let mut host = existing_host();
    let id = host.id.clone();
    let saved_key = CredentialRef::new("fixture-saved-jump-key").unwrap();
    host.route.jump_hosts = vec![
        ManagedJumpHost {
            name: "key jump".into(),
            endpoint: host.endpoint.clone(),
            authentication: Some(SshAuthentication::PrivateKey {
                path: Some("original-key".into()),
                secret: Some(saved_key.clone()),
                passphrase: None,
            }),
            authentication_mode: HostAuthenticationMode::PrivateKey,
        },
        ManagedJumpHost {
            name: "agent jump".into(),
            endpoint: host.endpoint.clone(),
            authentication: Some(SshAuthentication::Agent),
            authentication_mode: HostAuthenticationMode::Agent,
        },
    ];
    let (_runtime, panel, visual) = fixture(app, vec![host], Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.edit_host(&id, window, cx);
    });

    for path in ["replacement-key", "", "original-key"] {
        update_panel(&panel, visual, |panel, window, cx| {
            let editor = panel.editor.as_mut().unwrap();
            editor.jumps[0].key_path.update(cx, |input, cx| {
                input.replace_all(path, window, cx);
            });
            let draft = editor.to_draft(&[], cx).unwrap();
            let Some(SshAuthentication::PrivateKey { secret, .. }) =
                draft.route.jump_hosts[0].authentication.as_ref()
            else {
                panic!("跳板应保持私钥认证");
            };
            let changes = editor.credential_changes(cx);
            if path == "replacement-key" {
                assert!(secret.is_none(), "新文件路径应供探测直接使用");
                assert!(matches!(
                    changes.as_slice(),
                    [HostCredentialChange::Clear {
                        slot: HostCredentialSlot::JumpPrivateKey(0)
                    }]
                ));
            } else {
                assert_eq!(secret.as_ref(), Some(&saved_key));
                assert!(changes.is_empty(), "取消或撤销不应清除旧私钥");
            }
        });
    }
    update_panel(&panel, visual, |panel, window, cx| {
        panel.editor.as_ref().unwrap().jumps[0]
            .key_path
            .update(cx, |input, cx| {
                input.replace_all("replacement-key", window, cx)
            });
        panel.move_jump(0, false, window, cx);
        let editor = panel.editor.as_mut().unwrap();
        assert!(matches!(
            editor.credential_changes(cx).as_slice(),
            [HostCredentialChange::Clear {
                slot: HostCredentialSlot::JumpPrivateKey(1)
            }]
        ));
        let draft = editor.to_draft(&[], cx).unwrap();
        assert!(matches!(
            draft.route.jump_hosts[1].authentication,
            Some(SshAuthentication::PrivateKey {
                secret: None,
                ref path,
                ..
            }) if path.as_deref() == Some(std::path::Path::new("replacement-key"))
        ));
    });
}

/// The title bar of the host editor only retains the close action; no rendering of the favorite entries is performed anymore.
/// @author kongweiguang
#[gpui_kit::test]
fn host_editor_header_renders_close_without_favorite(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    let labels = visual.update(|window, _| {
        gpui_kit::base::test_support::snapshots(window)
            .into_iter()
            .filter_map(|item| item.label().map(str::to_owned))
            .collect::<Vec<_>>()
    });
    let close_label = crate::locale::text("关闭连接编辑器", "Close connection editor");
    assert!(
        labels.iter().any(|label| label == close_label.as_ref()),
        "标题栏必须保留关闭按钮"
    );
    assert!(
        !labels
            .iter()
            .any(|label| label.contains("收藏") || label.contains("favorite")),
        "主机编辑器不应再渲染收藏按钮"
    );
}

/// Long feedback should only occupy the existing sidebar space. It’s important to ensure that the text and button borders are properly aligned, so as to avoid verifying only the beginning of the text while missing any compressed portions of the text.
/// @author kongweiguang
#[gpui_kit::test]
fn host_editor_feedback_preserves_field_and_action_positions(app: &mut TestAppContext) {
    for local in [false, true] {
        let (runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
        visual.simulate_resize(gpui_kit::size(gpui_kit::px(1000.), gpui_kit::px(700.)));
        update_panel(&panel, visual, |panel, window, cx| {
            if local {
                panel.begin_create_local_host(None, window, cx);
            } else {
                panel.begin_create_host(window, cx);
            }
        });
        pump_runtime(&runtime, visual);
        update_panel(&panel, visual, |panel, _, cx| {
            panel.status = None;
            panel.local_hosts.status = None;
            cx.notify();
        });
        let (field, save) = if local {
            (
                "connections-local-editor-viewport",
                "connections-local-editor-save",
            )
        } else {
            ("connections-editor-username-row", "connections-editor-save")
        };
        let field_before = visual.debug_bounds(field).expect("表单字段应可测量");
        let save_before = visual.debug_bounds(save).expect("保存按钮应可测量");
        let viewport = if local {
            "connections-local-editor-viewport"
        } else {
            "connections-editor-viewport"
        };
        let viewport_before = visual.debug_bounds(viewport).expect("正文视口应可测量");
        update_panel(&panel, visual, |panel, _, cx| {
            if local {
                panel.local_hosts.status = Some("读取失败，请重试。".repeat(12));
            } else {
                panel.status = Some("连接测试失败，请重试。".repeat(12));
            }
            cx.notify();
        });
        assert!(visual.debug_bounds("connections-editor-feedback").is_none());
        assert_eq!(
            visual.debug_bounds(field).expect("字段仍应存在"),
            field_before
        );
        assert_eq!(
            visual.debug_bounds(save).expect("保存按钮仍应存在"),
            save_before
        );
        assert_eq!(visual.debug_bounds(viewport), Some(viewport_before));
        update_panel(&panel, visual, |panel, _, cx| {
            if local {
                panel.local_hosts.status = None;
            } else {
                panel.status = None;
            }
            cx.notify();
        });
        assert!(visual.debug_bounds("connections-editor-feedback").is_none());
        assert_eq!(visual.debug_bounds(viewport), Some(viewport_before));
        assert_eq!(visual.debug_bounds(save), Some(save_before));
    }
}

/// The border and details of incorrect fields should not change the line height or text range, to avoid additional layout fluctuations beyond the intended positioning.
/// @author kongweiguang
#[gpui_kit::test]
fn field_error_keeps_row_and_viewport_geometry(app: &mut TestAppContext) {
    use crate::features::connections::form::{HostEditorField, HostEditorValidationIssue};

    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(1000.), gpui_kit::px(700.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
    });
    let row = visual
        .debug_bounds("connections-editor-username-row")
        .unwrap();
    let viewport = visual.debug_bounds("connections-editor-viewport").unwrap();
    let save = visual.debug_bounds("connections-editor-save").unwrap();
    update_panel(&panel, visual, |panel, _, cx| {
        panel.editor.as_mut().unwrap().validation_issue = Some(HostEditorValidationIssue {
            field: HostEditorField::Username,
            section: HostEditorSection::Properties,
            message: "请输入有效用户名。".repeat(40),
        });
        cx.notify();
    });
    assert_eq!(
        visual.debug_bounds("connections-editor-username-row"),
        Some(row)
    );
    assert_eq!(
        visual.debug_bounds("connections-editor-viewport"),
        Some(viewport)
    );
    assert_eq!(visual.debug_bounds("connections-editor-save"), Some(save));
}

/// Changing the name or label only cancels the corresponding verification checks. Tests that have already been completed and whose connection parameters remain unchanged will still be considered valid.
/// @author kongweiguang
#[gpui_kit::test]
fn metadata_edits_clear_their_error_without_invalidating_probe(app: &mut TestAppContext) {
    use crate::features::connections::form::{HostEditorField, HostEditorValidationIssue};
    use kerminal_application::connections::probe::{
        ConnectionProbeOutcome, ProbeVerificationLevel,
    };

    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx)
    });
    for field in [HostEditorField::Name, HostEditorField::Tags] {
        update_panel(&panel, visual, |panel, window, cx| {
            let editor = panel.editor.as_mut().unwrap();
            editor.validation_issue = Some(HostEditorValidationIssue {
                field,
                section: HostEditorSection::Properties,
                message: "元数据无效".into(),
            });
            panel.status = Some("元数据无效".into());
            panel.probe_outcome = Some(ConnectionProbeOutcome::Verified(
                ProbeVerificationLevel::SshAuthenticated,
            ));
            let input = match field {
                HostEditorField::Name => editor.inputs.name.clone(),
                _ => editor.inputs.tags.clone(),
            };
            input.update(cx, |input, cx| input.replace_all("已修正", window, cx));
        });
        visual.update(|_, app| {
            let panel = panel.read(app);
            assert!(panel.editor.as_ref().unwrap().validation_issue.is_none());
            assert!(panel.status.is_none());
            assert!(panel.probe_outcome.is_some());
        });
    }
}

/// The late arrival receipt cannot be filled in with hidden fields. The default values returned must be protected and handled manually. Other shells or argv should not be used together with these values.
/// @author kongweiguang
#[gpui_kit::test]
fn interrupted_local_defaults_resume_without_overwriting_edits(app: &mut TestAppContext) {
    let (profiles, release) = delayed_profiles();
    let (runtime, panel, visual) =
        fixture_with_profiles(app, Vec::new(), Vec::new(), Some(profiles));
    for (manual_shell, manual_args) in [("", ""), ("", "--manual"), ("cmd.exe", "")] {
        let command_edited = !manual_shell.is_empty() || !manual_args.is_empty();
        update_panel(&panel, visual, |panel, window, cx| {
            panel.begin_create_local_host(None, window, cx);
        });
        pump_runtime(&runtime, visual);
        update_panel(&panel, visual, |panel, window, cx| {
            panel.activate_remote_protocol(RemoteProtocol::Ssh, window, cx);
        });
        release.add_permits(1);
        pump_runtime(&runtime, visual);
        visual.update(|_, app| {
            let editor = panel.read(app).local_hosts.editor.as_ref().unwrap();
            assert!(editor.shell.read(app).value().is_empty());
        });
        update_panel(&panel, visual, |panel, window, cx| {
            panel.activate_local_host_editor(window, cx);
            if !manual_args.is_empty() {
                panel
                    .local_hosts
                    .editor
                    .as_ref()
                    .unwrap()
                    .args
                    .update(cx, |input, cx| input.replace_all(manual_args, window, cx));
            }
            if !manual_shell.is_empty() {
                panel
                    .local_hosts
                    .editor
                    .as_ref()
                    .unwrap()
                    .shell
                    .update(cx, |input, cx| input.replace_all(manual_shell, window, cx));
            }
        });
        release.add_permits(1);
        pump_runtime(&runtime, visual);
        visual.update(|_, app| {
            let panel = panel.read(app);
            let editor = panel.local_hosts.editor.as_ref().unwrap();
            assert_eq!(
                editor.shell.read(app).value().as_str(),
                if command_edited {
                    manual_shell.to_owned()
                } else {
                    default_profile().shell
                }
            );
            assert_eq!(editor.cwd.read(app).value().as_str(), "C:\\fixture");
            assert_eq!(
                editor.args.read(app).value().as_str(),
                if command_edited {
                    manual_args
                } else {
                    "-NoLogo"
                }
            );
            assert_eq!(panel.local_host_is_dirty(app), command_edited);
        });
        if command_edited {
            update_panel(&panel, visual, |panel, window, cx| {
                panel.cancel_editor(window, cx)
            });
            visual.update(|_, app| assert!(panel.read(app).pending_editor_discard));
            update_panel(&panel, visual, |panel, window, cx| {
                panel.confirm_discard_editor(window, cx)
            });
        } else {
            close_clean_editor(&panel, visual);
        }
    }
}

/// The explicitly selected saved profile remains valid even after protocol interruptions. Retries cannot be reduced to simply filling in empty fields.
/// @author kongweiguang
#[gpui_kit::test]
fn interrupted_profile_selection_retains_request_snapshot(app: &mut TestAppContext) {
    let release_default = Arc::new(Semaphore::new(0));
    let release_selected = Arc::new(Semaphore::new(0));
    let profile = default_profile();
    let profile_id = profile.id.clone();
    let row = Arc::new(Mutex::new(VersionedProfile {
        profile,
        revision: ConfigRevision::from_sha256("stored-revision".into()),
    }));
    let profiles = ProfileService::new(
        Arc::new(DelayedProfileDirectory {
            release_default: release_default.clone(),
            selected: Some((row, release_selected.clone())),
        }),
        Arc::new(NoPlatformShellFallback),
    );
    let (runtime, panel, visual) =
        fixture_with_profiles(app, Vec::new(), Vec::new(), Some(profiles));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx)
    });
    release_default.add_permits(1);
    pump_runtime(&runtime, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        panel
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .args
            .update(cx, |input, cx| {
                input.replace_all("--before-request", window, cx)
            });
        panel.use_local_profile(profile_id, cx);
    });
    pump_runtime(&runtime, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Ssh, window, cx)
    });
    release_selected.add_permits(1);
    pump_runtime(&runtime, visual);
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_local_host_editor(window, cx);
        panel
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .env
            .update(cx, |input, cx| {
                input.replace_all("KEEP=after-request", window, cx)
            });
    });
    release_selected.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|_, app| {
        let panel = panel.read(app);
        let editor = panel.local_hosts.editor.as_ref().unwrap();
        assert_eq!(editor.args.read(app).value().as_str(), "-NoLogo");
        assert_eq!(editor.env.read(app).value().as_str(), "KEEP=after-request");
        assert!(panel.local_host_is_dirty(app));
    });
}

/// For both default settings and explicit profiles, separate gates are used to maintain the real-time read links and geometric constraints within narrow windows. This ensures that delayed projections can be accurately reproduced.
/// @author kongweiguang
fn pending_local_profile_fixture(
    app: &mut TestAppContext,
) -> (
    Runtime,
    Entity<ConnectionsPanel>,
    &mut VisualTestContext,
    Arc<Semaphore>,
) {
    let release_default = Arc::new(Semaphore::new(0));
    let release_selected = Arc::new(Semaphore::new(0));
    let mut selected = default_profile();
    selected.id = "fixture-selected".into();
    selected.name = "Selected Profile".into();
    selected.is_default = false;
    selected.shell = "C:\\selected\\pwsh.exe".into();
    selected.args = vec!["--selected".into()];
    selected.cwd = Some("C:\\selected".into());
    selected.env = BTreeMap::from([("SELECTED".into(), "profile".into())]);
    let profiles = ProfileService::new(
        Arc::new(DelayedProfileDirectory {
            release_default: release_default.clone(),
            selected: Some((
                Arc::new(Mutex::new(VersionedProfile {
                    profile: selected,
                    revision: ConfigRevision::from_sha256("selected-revision".into()),
                })),
                release_selected.clone(),
            )),
        }),
        Arc::new(NoPlatformShellFallback),
    );
    let (runtime, panel, visual) =
        fixture_with_profiles(app, Vec::new(), Vec::new(), Some(profiles));
    visual.simulate_resize(gpui_kit::size(gpui_kit::px(800.), gpui_kit::px(600.)));
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_local_host(None, window, cx)
    });
    release_default.add_permits(1);
    pump_runtime(&runtime, visual);
    update_panel(&panel, visual, |panel, _, cx| {
        panel.use_local_profile("fixture-selected".into(), cx)
    });
    pump_runtime(&runtime, visual);
    (runtime, panel, visual, release_selected)
}

/// Both the save button and the shared save interface require waiting for the selected profile to be processed. You cannot submit old parameters before using the new ones to refresh the form.
/// @author kongweiguang
#[gpui_kit::test]
fn pending_local_profile_blocks_save_until_projection_finishes(app: &mut TestAppContext) {
    let (runtime, panel, visual, release) = pending_local_profile_fixture(app);
    let before = visual
        .debug_bounds("connections-local-editor-viewport")
        .expect("正文应保持可测量");
    let (save_bounds, profile_bounds, clickable) = visual.update(|window, _| {
        let button = gpui_kit::base::test_support::find(
            window,
            &[],
            &gpui_kit::ElementId::from("connections-local-editor-save"),
        )
        .expect("生产保存按钮必须存在");
        let profile = gpui_kit::base::test_support::find(
            window,
            &[],
            &gpui_kit::ElementId::from("connections-local-profile-picker"),
        )
        .expect("Profile 入口仍须可用");
        (button.bounds(), profile.bounds(), button.supports_click())
    });
    assert!(!clickable, "读取所选 Profile 时不应允许提交旧参数");
    visual.simulate_click(profile_bounds.center(), Default::default());
    draw(visual);
    visual.update(|window, _| {
        assert!(
            gpui_kit::base::test_support::snapshots(window)
                .iter()
                .any(|node| node.visible()
                    && node.role() == Some(gpui_kit::Role::MenuItem)
                    && node.label() == Some("Selected Profile")),
            "读取期间仍应能打开 Profile 菜单改选"
        );
    });
    visual.simulate_keystrokes("escape");
    draw(visual);
    visual.simulate_click(save_bounds.center(), Default::default());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.save_local_host(window, cx);
        assert!(!panel.local_hosts.saving, "保存入口也必须经过同一门禁");
        assert!(panel.local_hosts.default_target_request.is_some());
    });
    release.add_permits(1);
    pump_runtime(&runtime, visual);
    visual.update(|window, app| {
        let panel = panel.read(app);
        let editor = panel.local_hosts.editor.as_ref().unwrap();
        assert_eq!(
            editor.shell.read(app).value().as_str(),
            "C:\\selected\\pwsh.exe"
        );
        assert_eq!(editor.args.read(app).value().as_str(), "--selected");
        assert!(panel.local_hosts.default_target_request.is_none());
        let button = gpui_kit::base::test_support::find(
            window,
            &[],
            &gpui_kit::ElementId::from("connections-local-editor-save"),
        )
        .unwrap();
        assert!(button.supports_click(), "读取完成后可直接保存");
        assert_eq!(button.bounds(), save_bounds);
        let profile = gpui_kit::base::test_support::find(
            window,
            &[],
            &gpui_kit::ElementId::from("connections-local-profile-picker"),
        )
        .unwrap();
        assert_eq!(profile.bounds(), profile_bounds);
    });
    assert_eq!(
        visual.debug_bounds("connections-local-editor-viewport"),
        Some(before),
        "读取状态不能挤动表单正文"
    );
}

/// After simulating the process of persistent boundary freezing, the actual receipt message is delivered again. It can be confirmed that both the draft version and any unknown results are not overwritten.
/// @author kongweiguang
#[gpui_kit::test]
fn late_local_profile_preserves_frozen_save_draft_and_status(app: &mut TestAppContext) {
    for unknown in [false, true] {
        let (runtime, panel, visual, release) = pending_local_profile_fixture(app);
        update_panel(&panel, visual, |panel, _, cx| {
            panel.local_hosts.saving = !unknown;
            panel.local_hosts.save_outcome_unknown = unknown;
            panel.status = Some("保存结果必须保留".into());
            panel.local_hosts.status = panel.status.clone();
            cx.notify();
        });
        release.add_permits(1);
        pump_runtime(&runtime, visual);
        visual.update(|_, app| {
            let panel = panel.read(app);
            let editor = panel.local_hosts.editor.as_ref().unwrap();
            let original = default_profile();
            assert_eq!(editor.shell.read(app).value().as_str(), original.shell);
            assert_eq!(editor.args.read(app).value().as_str(), "-NoLogo");
            assert_eq!(editor.cwd.read(app).value().as_str(), "C:\\fixture");
            assert_eq!(editor.env.read(app).value().as_str(), "FIXTURE=profile");
            assert_eq!(panel.status.as_deref(), Some("保存结果必须保留"));
            assert_eq!(panel.local_hosts.status, panel.status);
            assert_eq!(panel.local_hosts.saving, !unknown);
            assert_eq!(panel.local_hosts.save_outcome_unknown, unknown);
            assert!(panel.local_hosts.default_target_request.is_none());
        });
    }
}

/// Continuing the editing process should return to the visible fields that the user left just now, without focusing on any names that have not been rendered in the current partition.
/// @author kongweiguang
#[gpui_kit::test]
fn keep_editing_restores_visible_remote_and_local_input_focus(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
        panel.select_editor_section(HostEditorSection::Network, window, cx);
        panel
            .editor
            .as_ref()
            .unwrap()
            .inputs
            .keepalive
            .update(cx, |input, cx| input.replace_all("45", window, cx));
    });
    update_panel(&panel, visual, |panel, window, cx| {
        let focus = panel
            .editor
            .as_ref()
            .unwrap()
            .inputs
            .keepalive
            .read(cx)
            .focus_handle(cx);
        window.focus(&focus, cx);
        panel.cancel_editor(window, cx);
    });
    visual.update(|window, app| {
        let panel = panel.read(app);
        assert!(panel.pending_editor_discard);
        assert!(panel.discard_focus.contains_focused(window, app));
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.keep_editor_open(window, cx)
    });
    visual.update(|window, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        assert_eq!(editor.section, HostEditorSection::Network);
        assert!(
            editor
                .inputs
                .keepalive
                .read(app)
                .focus_handle(app)
                .is_focused(window)
        );
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.cancel_editor(window, cx);
        panel.confirm_discard_editor(window, cx);
        panel.begin_create_local_host(None, window, cx);
        panel.select_local_host_section(LocalHostEditorSection::Terminal, window, cx);
        panel
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .env
            .update(cx, |input, cx| input.replace_all("KEEP=focus", window, cx));
    });
    update_panel(&panel, visual, |panel, window, cx| {
        let focus = panel
            .local_hosts
            .editor
            .as_ref()
            .unwrap()
            .env
            .read(cx)
            .focus_handle(cx);
        window.focus(&focus, cx);
        panel.cancel_editor(window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.keep_editor_open(window, cx)
    });
    visual.update(|window, app| {
        let editor = panel.read(app).local_hosts.editor.as_ref().unwrap();
        assert_eq!(editor.section, LocalHostEditorSection::Terminal);
        assert!(editor.env.read(app).focus_handle(app).is_focused(window));
    });
}

/// When the previous focus was on an unmounted partition, continued editing should be performed on the currently visible fields, rather than restoring the focus to the old partition.
/// @author kongweiguang
#[gpui_kit::test]
fn keep_editing_falls_back_to_current_section_after_focus_unmount(app: &mut TestAppContext) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.begin_create_host(window, cx);
        panel.select_editor_section(HostEditorSection::Network, window, cx);
        panel
            .editor
            .as_ref()
            .unwrap()
            .inputs
            .keepalive
            .update(cx, |input, cx| input.replace_all("45", window, cx));
    });
    update_panel(&panel, visual, |panel, window, cx| {
        let focus = panel
            .editor
            .as_ref()
            .unwrap()
            .inputs
            .keepalive
            .read(cx)
            .focus_handle(cx);
        window.focus(&focus, cx);
        panel.cancel_editor(window, cx);
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.select_editor_section(HostEditorSection::Terminal, window, cx)
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.keep_editor_open(window, cx)
    });
    visual.update(|window, app| {
        let editor = panel.read(app).editor.as_ref().unwrap();
        assert_eq!(editor.section, HostEditorSection::Terminal);
        assert!(
            editor
                .inputs
                .term
                .read(app)
                .focus_handle(app)
                .is_focused(window)
        );
    });
}
