//! The extended page is hosted by the settings pop-up window. Only the confirmation for session restart and the acceptance of isolation requirements are retained here.
//! @author kongweiguang

use gpui_kit::{
    Window,
    component::{
        WindowExt as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
#[cfg(feature = "right-rail-acceptance")]
use kerminal_application::{AppError, AppResult};

/// The terminal identity and the SSH routing generation are checked together to prevent the reuse of old confirmations after connections with the same number are replaced.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RestartActivity {
    sessions: Vec<(String, bool)>,
    remote: Option<kerminal_application::connections::RemoteConnectionActivity>,
}

impl super::RootView {
    /// Only one restart confirmation chain is allowed per window, to avoid overlapping slow session snapshots and repeated clicks.
    ///
    /// The extended page is already in the setting pop-up. Restarting the request only terminates the process, without changing the page host.
    /// @author kongweiguang
    pub(super) fn begin_extensions_restart(
        &mut self,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        if self.extensions_restart_pending {
            return;
        }
        self.extensions_restart_pending = true;
        self.check_extensions_restart_sessions(None, window, cx);
    }

    /// Query the shared session table. After confirmation, re-check the identity collection. Any changes to the session must be re-verified.
    ///
    /// @author kongweiguang
    fn check_extensions_restart_sessions(
        &mut self,
        approved: Option<RestartActivity>,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let remote = self.services.remote_connections.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |_| async move {
                    let sessions = sessions
                        .list(kerminal_application::sessions::SessionFilter::default())
                        .await?;
                    let remote = match remote {
                        Some(remote) => Some(remote.activity()?),
                        None => None,
                    };
                    Ok(RestartActivity {
                        sessions: active_session_ids(&sessions),
                        remote,
                    })
                })
                .await;
            let _ = this.update_in(cx, |root, window, cx| {
                if root.host_shutdown_requested || root.pending_quit_intent.is_some() {
                    root.extensions_restart_pending = false;
                    return;
                }
                match result {
                    Err(error) => {
                        root.extensions_restart_pending = false;
                        root.status = Some(error.public_message().to_owned().into());
                        cx.notify();
                    }
                    Ok(current) => {
                        if (current.sessions.is_empty()
                            && current
                                .remote
                                .as_ref()
                                .is_none_or(|value| value.routes == 0))
                            || approved.as_ref() == Some(&current)
                        {
                            root.extensions_restart_pending = false;
                            root.request_quit(super::QuitIntent::RestartForExtensions, cx);
                        } else {
                            root.confirm_extensions_restart(current, window, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// The number of sessions comes from the shared session registry; SSH represents a subset of the total number of terminals, rather than an additional count.
    ///
    /// Confirm that the chain does not hold any page entities. After the pop-up window is closed, any late-confirmations must also be able to remove the redaction marks.
    /// @author kongweiguang
    fn confirm_extensions_restart(
        &mut self,
        activity: RestartActivity,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let total = activity.sessions.len();
        let ssh = activity.sessions.iter().filter(|(_, ssh)| *ssh).count();
        let routes = activity.remote.as_ref().map_or(0, |value| value.routes);
        let entity = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            // The dialog builder is named Fn. The button callbacks respectively obtain weak references and new clones of the session snapshot.
            let cancel_entity = entity.clone();
            let confirm_entity = entity.clone();
            let confirm_sessions = activity.clone();
            let keyboard_entity = entity.clone();
            let keyboard_sessions = activity.clone();
            let keyboard_cancel_entity = entity.clone();
            dialog.centered().width(px(460.)).close_button(false).overlay_closable(false)
                .title(crate::locale::text("重启 Kerminal", "Restart Kerminal"))
                .child(div().child(crate::locale::text(
                    format!("当前有 {total} 个活动终端会话，其中 {ssh} 个 SSH 终端；另有 {routes} 条 SSH 连接路由（可能包含这些终端）。重启将关闭它们。"),
                    format!("There are {total} active terminal sessions, including {ssh} SSH terminals, and {routes} SSH connection routes (which may include those terminals). Restarting will close them."),
                )))
                .footer(div().flex().justify_end().gap_2()
                    .child(Button::new("extensions-restart-cancel").label(crate::locale::text("取消", "Cancel"))
                        .on_click(move |_, window, app| {
                            if let Some(entity) = cancel_entity.upgrade() {
                                entity.update(app, |root, _| root.extensions_restart_pending = false);
                            }
                            window.close_dialog(app);
                        }))
                    .child(Button::new("extensions-restart-confirm").primary().label(crate::locale::text("重启", "Restart"))
                        .on_click(move |_, window, app| {
                            window.close_dialog(app);
                            if let Some(entity) = confirm_entity.upgrade() {
                                entity.update(app, |root, cx| root.check_extensions_restart_sessions(Some(confirm_sessions.clone()), window, cx));
                            }
                        })))
                .on_ok(move |_, window, app| {
                    if let Some(entity) = keyboard_entity.upgrade() {
                        entity.update(app, |root, cx| root.check_extensions_restart_sessions(Some(keyboard_sessions.clone()), window, cx));
                    }
                    true
                })
                .on_cancel(move |_, _, app| {
                    if let Some(entity) = keyboard_cancel_entity.upgrade() {
                        entity.update(app, |root, _| root.extensions_restart_pending = false);
                    }
                    true
                })
        });
    }

    /// The acceptance process includes the use of real-time settings for pop-up window positioning, along with extended categories. The real-life lifecycle of services and navigation is also preserved.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub fn extensions_acceptance_open(
        &mut self,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AppResult<()> {
        self.open_preferences_tab(window, cx);
        if !self.preferences_tab_is_selected() {
            return Err(AppError::conflict("设置标签页未能打开"));
        }
        self.preferences_panel
            .update(cx, |panel, cx| panel.open_extensions_section(window, cx));
        // If the service is missing or the page creation fails, it will fail immediately, preventing an empty snapshot from being reported only after a timeout occurs.
        if !self.preferences_panel.read(cx).extensions_page_exists() {
            return Err(AppError::not_found("扩展页面不可用"));
        }
        Ok(())
    }

    /// The acceptance process will consider the isolated test package as a valid file selection result. Production pre-verification and confirmation of the gate will be retained.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub fn extensions_acceptance_inspect_file(
        &mut self,
        path: std::path::PathBuf,
        cx: &mut gpui_kit::Context<Self>,
    ) -> AppResult<()> {
        self.preferences_panel.update(cx, |panel, cx| {
            panel.extensions_acceptance_inspect_file(path, cx)
        })
    }

    /// When the page does not exist, it should be clearly returned as “None”. It cannot be treated as an empty directory if the page doesn’t belong to any extended categories at all.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub fn extensions_acceptance_snapshot(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<crate::features::extensions::ExtensionsAcceptanceSnapshot> {
        self.preferences_panel
            .read(cx)
            .extensions_acceptance_snapshot(cx)
    }
}

/// It only counts the lifespan of resources that may still be occupied during a session, and sorts them so that repeated queries do not depend on the registry order.
fn active_session_ids(sessions: &[kerminal_domain::sessions::SessionInfo]) -> Vec<(String, bool)> {
    use kerminal_domain::sessions::{SessionLifecycle, SessionTarget};
    let mut active = sessions
        .iter()
        .filter(|session| {
            matches!(
                session.lifecycle,
                SessionLifecycle::Starting | SessionLifecycle::Running | SessionLifecycle::Closing
            )
        })
        .map(|session| {
            (
                session.session_id.to_string(),
                matches!(&session.target, SessionTarget::Ssh(_)),
            )
        })
        .collect::<Vec<_>>();
    active.sort_unstable();
    active
}

#[cfg(test)]
#[path = "../../tests/unit/root_extensions.rs"]
mod tests;
