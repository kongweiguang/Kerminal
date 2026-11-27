//! SSH 安全字段在真实编辑器中的脏状态、协议缓存和草稿投影回归。
//!
//! @author kongweiguang

use gpui_kit::TestAppContext;
use kerminal_domain::connections::{RemoteProtocol, SshHostKeyPolicy};

use super::connections_editor_dirty_tests::{fixture, update_panel};

/// 修改与撤销要参与真实关闭门禁，切换协议后继续保留原草稿并投影进保存请求。
/// @author kongweiguang
#[gpui_kit::test]
fn ssh_security_fields_survive_protocol_switch_and_return_to_clean_baseline(
    app: &mut TestAppContext,
) {
    let (_runtime, panel, visual) = fixture(app, Vec::new(), Vec::new());
    update_panel(&panel, visual, |panel, window, cx| {
        panel.create_host_with_protocol(RemoteProtocol::Ssh, window, cx);
    });
    update_panel(&panel, visual, |panel, _, cx| {
        let editor = panel.editor.as_mut().expect("SSH editor");
        assert!(!editor.is_dirty(cx));
        editor.forward_agent = true;
        editor.host_key_policy = SshHostKeyPolicy::Strict;
        assert!(editor.is_dirty(cx));
        let draft = editor.to_draft(&[], cx).expect("SSH draft");
        assert!(draft.terminal_options.forward_agent);
        assert_eq!(
            draft.terminal_options.host_key_policy,
            SshHostKeyPolicy::Strict
        );
    });
    update_panel(&panel, visual, |panel, window, cx| {
        panel.activate_remote_protocol(RemoteProtocol::Sftp, window, cx);
        panel.activate_remote_protocol(RemoteProtocol::Ssh, window, cx);
        let editor = panel.editor.as_mut().expect("restored SSH editor");
        assert!(editor.forward_agent);
        assert_eq!(editor.host_key_policy, SshHostKeyPolicy::Strict);
        assert!(editor.is_dirty(cx));
        editor.forward_agent = false;
        editor.host_key_policy = SshHostKeyPolicy::AutoTrust;
        assert!(!editor.is_dirty(cx));
    });
}
