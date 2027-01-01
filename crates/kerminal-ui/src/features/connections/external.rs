//! Username authentication, password verification, and transfer of responsibilities to the consumer for managing external launch targets.
//!
//! @author kongweiguang

use gpui_kit::{
    ClickEvent, Context, Focusable as _, IntoElement, Window,
    component::{
        Disableable,
        button::{Button, ButtonVariants},
        input::Input,
    },
    div,
    prelude::*,
    rems,
};
use kerminal_application::platform::external_launch::{
    ExternalLaunchIntent, ExternalLaunchOutcome, ExternalLaunchRequest, ExternalRoutedTarget,
    ExternalTargetClassification,
};
use kerminal_domain::connections::RemoteProtocol;

use crate::theme::ThemeTokens;

use super::panel::{ConnectionsEvent, ConnectionsPanel, PendingAction};

impl ConnectionsPanel {
    /// The failure/progress information in the credential card is only displayed in the dedicated fields. The normal panel status is not visible in prompt-only mode.
    ///
    /// @author kongweiguang
    fn set_external_prompt_error(&mut self, text: impl Into<gpui_kit::SharedString>) {
        self.external_prompt_message = Some(super::panel::ExternalPromptMessage {
            text: text.into(),
            is_error: true,
        });
    }

    /// For messages that are still being processed, use plain text colors. This helps prevent users from misunderstanding “verification in progress” as a failure.
    ///
    /// @author kongweiguang
    fn set_external_prompt_progress(&mut self, text: impl Into<gpui_kit::SharedString>) {
        self.external_prompt_message = Some(super::panel::ExternalPromptMessage {
            text: text.into(),
            is_error: false,
        });
    }

    /// When the button is clicked, canceled, successfully transferred, or closed, the message will be cleared to prevent the next request from inheriting the previous errors.
    ///
    /// @author kongweiguang
    fn clear_external_prompt_message(&mut self) {
        self.external_prompt_message = None;
    }

    /// The "Remote Host Deletion" option becomes a modal dialog only when the target row is still visible. If this setting is changed, the row will no longer remain visible after deletion.
    ///
    /// @author kongweiguang
    pub(super) fn host_deletion_confirmation_visible(&self) -> bool {
        self.pending_host_deletion
            .as_ref()
            .is_some_and(|pending| self.rows.iter().any(|host| host.id == pending.host_id))
    }

    /// Group deletion also requires that the current group snapshot still contains the target, to avoid the confirmation layer becoming invisible after replacement.
    ///
    /// @author kongweiguang
    pub(super) fn group_deletion_confirmation_visible(&self) -> bool {
        self.pending_group_deletion
            .as_ref()
            .is_some_and(|pending| self.groups.iter().any(|group| group.id == pending.group_id))
    }

    /// Root observes the facts to be confirmed on the same panel, and elevates one-time authentication and local host deletion to a full workspace modal.
    ///
    /// @author kongweiguang
    pub(crate) fn root_confirmation_active(&self) -> bool {
        self.pending_external_username.is_some()
            || self.pending_external_password.is_some()
            || self.host_deletion_confirmation_visible()
            || self.group_deletion_confirmation_visible()
            || self.local_hosts.pending_delete.is_some()
    }

    /// The full-screen modal initially gains the focus of the Root trap component. When input is required, the focus is then transferred to the currently authenticated field.
    ///
    /// @author kongweiguang
    pub(crate) fn focus_root_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = if self.pending_external_username.is_some() {
            Some(&self.external_username_input)
        } else if self.pending_external_password.is_some() {
            Some(&self.external_password_input)
        } else {
            None
        };
        let Some(input) = input else {
            return;
        };
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    /// The Escape method only calls the cancel path of the current owner. When a write operation is in progress or the result is unknown, the original confirmed snapshot is retained for verification purposes.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_root_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_external_username.is_some() {
            self.cancel_external_username(window, cx);
        } else if self.pending_external_password.is_some() {
            self.cancel_external_password(window, cx);
        } else if self.has_pending_deletion_confirmation() {
            self.cancel_pending_deletion_confirmation(cx);
        }
    }

    /// Save unprocessed external requests. It is required that users provide their usernames explicitly, to prevent guessing the current account or registering with incomplete information.
    pub fn request_external_username(
        &mut self,
        request: ExternalLaunchRequest,
        cx: &mut Context<Self>,
    ) {
        if self.pending_external_username.is_some() || self.pending_external_password.is_some() {
            self.status = Some(
                crate::locale::text(
                    "请先完成或取消当前连接确认，再处理新的外部请求。",
                    "Finish or cancel the current connection prompt before handling another external request.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if request
            .target
            .username
            .as_deref()
            .is_some_and(|username| !username.trim().is_empty())
        {
            self.status = Some(
                crate::locale::text(
                    "该外部请求已包含用户名，不能作为缺少用户名的请求继续。",
                    "This external request already contains a username and cannot continue through the missing-username prompt.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if !matches!(
            request.target.protocol,
            RemoteProtocol::Ssh | RemoteProtocol::Sftp
        ) {
            self.status = Some(
                crate::locale::text(
                    "当前只支持为 SSH/SFTP 外部请求补齐用户名。",
                    "Username entry is supported only for external SSH/SFTP requests.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.external_launch.is_none() {
            self.status = Some(
                crate::locale::text(
                    "外部启动服务不可用；尚未创建连接目标。",
                    "The external launch service is unavailable; no connection target was created.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }

        self.cancel_connection_request(cx);
        self.pending_external_username = Some(request);
        self.external_username_submitting = false;
        self.clear_external_prompt_message();
        self.status = Some(
            crate::locale::text(
                "请输入本次连接的登录用户名；系统不会猜测当前账户。",
                "Enter the login username for this request; the current account will not be guessed.",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// After verifying the explicit account, continue the application routing using the original
    /// parsing request. Then, proceed with the existing password and migration process. Regular
    /// accounts will be retained during the processing period and cannot be edited. If it fails, it
    /// can be retried directly. Only when the transfer is successful or canceled, will the data be
    /// cleared to avoid losing any information or causing errors in the next request.
    /// @author kongweiguang
    pub(super) fn submit_external_username(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if self.external_username_submitting {
            return;
        }
        let Some(request) = self.pending_external_username.as_ref().cloned() else {
            return;
        };
        let Some(service) = self.external_launch.clone() else {
            self.set_external_prompt_error(crate::locale::text(
                "外部启动服务不可用；尚未创建连接目标。",
                "The external launch service is unavailable; no connection target was created.",
            ));
            self.status = Some(
                crate::locale::text(
                    "外部启动服务不可用；尚未创建连接目标。",
                    "The external launch service is unavailable; no connection target was created.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let username = match validate_external_username(&super::form::read_input(
            &self.external_username_input,
            cx,
        )) {
            Ok(username) => username,
            Err(error) => {
                let message = super::panel::localized_error(&error);
                self.set_external_prompt_error(message.clone());
                self.status = Some(message);
                cx.notify();
                return;
            }
        };

        let ticket = self.external_username_gate.begin();
        let generation = ticket.generation();
        self.external_username_submitting = true;
        self.set_external_prompt_progress(crate::locale::text(
            "正在解析目标…",
            "Resolving the target…",
        ));
        let executor = self.executor.clone();
        let worker_request = request.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled(
                            "外部连接用户名补齐已取消",
                        ));
                    }
                    let outcome = service.supply_username(request, username).await?;
                    if cancellation.is_cancelled() {
                        // The route may already have registered temporary targets. Discarding the failed transfers will cause the leases to be released according to RAII principles.
                        drop(outcome);
                        return Err(kerminal_application::AppError::cancelled(
                            "外部连接用户名补齐已取消",
                        ));
                    }
                    Ok(outcome)
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |panel, cx| {
                    let Some(result) = take_current_external_username_result(
                        generation,
                        panel.external_username_gate.generation(),
                        result,
                    ) else {
                        return;
                    };
                    panel.external_username_submitting = false;
                    match result {
                        Ok(ExternalLaunchOutcome::Ready { target })
                        | Ok(ExternalLaunchOutcome::PasswordRequired { target }) => {
                            super::form::clear_input(&panel.external_username_input, window, cx);
                            panel.pending_external_username.take();
                            panel.clear_external_prompt_message();
                            panel.request_external_target(target, cx);
                        }
                        Ok(ExternalLaunchOutcome::UsernameRequired { request }) => {
                            panel.pending_external_username = Some(request);
                            let message = crate::locale::text(
                                "目标仍缺少有效用户名，请检查输入后重试。",
                                "The target still needs a valid username; review the input and try again.",
                            );
                            panel.set_external_prompt_error(message.clone());
                            panel.status = Some(message.to_string());
                            cx.notify();
                        }
                        Ok(ExternalLaunchOutcome::Ignored) => {
                            super::form::clear_input(&panel.external_username_input, window, cx);
                            panel.pending_external_username.take();
                            panel.clear_external_prompt_message();
                            panel.status = Some(crate::locale::text(
                                "外部请求未解析为 SSH/SFTP 连接，未创建目标。",
                                "The external request did not resolve to an SSH/SFTP connection; no target was created.",
                            ).to_string());
                            cx.notify();
                        }
                        Err(error) => {
                            panel.pending_external_username = Some(worker_request);
                            let message = super::panel::localized_error(&error);
                            panel.set_external_prompt_error(message.clone());
                            panel.status = Some(message);
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
        self.status = Some(
            crate::locale::text(
                "正在使用所填用户名继续外部连接…",
                "Continuing the external connection with the entered username…",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// Cancel the username prompt and invalidate the ongoing connection results; the request does not currently hold a temporary target lease.
    pub(super) fn cancel_external_username(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_connection_request(cx);
        self.external_username_gate.cancel();
        self.external_username_submitting = false;
        self.pending_external_username.take();
        self.clear_external_prompt_message();
        super::form::clear_input(&self.external_username_input, window, cx);
        self.status = Some(
            crate::locale::text(
                "已取消外部连接用户名提示，尚未创建临时连接目标。",
                "The external username prompt was cancelled; no temporary connection target was created.",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// When external targets require a password, it’s necessary to collect all relevant credentials at once. If a request is not completed within a certain time, the panel should be locked automatically, ensuring that the password doesn’t get passed to other targets.
    pub fn request_external_target(
        &mut self,
        target: ExternalRoutedTarget,
        cx: &mut Context<Self>,
    ) {
        if self.pending_external_username.is_some() || self.pending_external_password.is_some() {
            self.status = Some(
                crate::locale::text(
                    "请先完成或取消当前连接确认，再处理新的外部请求。",
                    "Finish or cancel the current connection prompt before handling another external request.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if !external_intent_supported(target.identity.protocol, &target.intent) {
            self.status = Some(
                crate::locale::text(
                    "外部请求的协议与动作不匹配，连接已取消。",
                    "The external request protocol does not match its action; the request was cancelled.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.cancel_connection_request(cx);
        if target.authentication_required {
            if self.external_launch.is_none() {
                self.set_external_prompt_error(crate::locale::text(
                    "外部密码服务不可用；未启动连接。",
                    "The external password service is unavailable; no connection was started.",
                ));
                self.status = Some(
                    crate::locale::text(
                        "外部密码服务不可用；未启动连接。",
                        "The external password service is unavailable; no connection was started.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            }
            self.pending_external_password = Some(target);
            self.external_authenticating = false;
            self.clear_external_prompt_message();
            self.status = Some(
                crate::locale::text(
                    "请输入本次外部连接密码。密码只保存在临时内存目标中。",
                    "Enter the password for this external connection. It is stored only in the temporary in-memory target.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.clear_external_prompt_message();
        self.emit_action(PendingAction::External(target), cx);
    }

    /// Only targets that belong to the same SSH agent can attempt to retrieve the password. When the panel is busy, no requests are processed to free up resources for pending tasks.
    ///
    /// @author kongweiguang
    pub(crate) fn request_external_password_retry(
        &mut self,
        mut target: ExternalRoutedTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        if !target.password_retry_available
            || target.identity.protocol != RemoteProtocol::Ssh
            || !matches!(&target.intent, ExternalLaunchIntent::SshTerminal { .. })
        {
            self.status = Some(
                crate::locale::text(
                    "该外部连接不能切换为密码重试。",
                    "This external connection cannot retry using a password.",
                )
                .to_string(),
            );
            cx.notify();
            return false;
        }
        if self.root_confirmation_active() || self.external_launch.is_none() {
            return false;
        }
        target.authentication_required = true;
        target.password_retry_available = false;
        self.request_external_target(target, cx);
        self.pending_external_password.is_some()
    }

    /// Only one-time inputs are provided to the same external startup service. The application entry is responsible for immediately canceling the operation; if it fails, the target data is retained for the user to re-enter later.
    pub(super) fn submit_external_password(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if self.external_authenticating {
            return;
        }
        let Some(target) = self.pending_external_password.as_ref().cloned() else {
            return;
        };
        let Some(service) = self.external_launch.clone() else {
            self.set_external_prompt_error(crate::locale::text(
                "外部密码服务不可用；未启动连接。",
                "The external password service is unavailable; no connection was started.",
            ));
            self.status = Some(
                crate::locale::text(
                    "外部密码服务不可用；未启动连接。",
                    "The external password service is unavailable; no connection was started.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };

        let password = super::form::read_input(&self.external_password_input, cx);
        if password.is_empty() || password.chars().any(char::is_control) {
            let message = crate::locale::text(
                "密码不能为空，也不能包含控制字符。",
                "Password cannot be empty or contain control characters.",
            );
            self.set_external_prompt_error(message.clone());
            self.status = Some(message.to_string());
            cx.notify();
            return;
        }

        super::form::clear_input(&self.external_password_input, window, cx);
        let auth_ticket = self.external_auth_gate.begin();
        self.external_authenticating = true;
        self.set_external_prompt_progress(crate::locale::text(
            "正在验证凭据…",
            "Verifying credentials…",
        ));
        let executor = self.executor.clone();
        let worker_lease = target.lease.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancellation| async move {
                    if cancellation.is_cancelled() {
                        return Err(kerminal_application::AppError::cancelled(
                            "外部连接密码输入已取消",
                        ));
                    }
                    service.provide_password(&worker_lease, password).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |panel, cx| {
                    if !panel.external_auth_gate.accepts(&auth_ticket) {
                        return;
                    }
                    panel.external_authenticating = false;
                    match result {
                        Ok(()) => {
                            panel.pending_external_password.take();
                            panel.clear_external_prompt_message();
                            panel.status = Some(crate::locale::text(
                                "临时凭据已保存到内存目标，正在移交外部连接…",
                                "Temporary credentials are ready in memory; handing off the external connection…",
                            ).to_string());
                            panel.emit_action(PendingAction::External(target), cx);
                        }
                        Err(error) => {
                            let message = super::panel::localized_error(&error);
                            panel.set_external_prompt_error(message.clone());
                            panel.status = Some(message);
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
        self.status = Some(
            crate::locale::text(
                "正在设置本次连接凭据…",
                "Preparing credentials for this connection…",
            )
            .to_string(),
        );
        cx.notify();
    }

    /// The submission of memory credentials cannot be canceled during the process, to avoid changes to external targets that are still in use after the submission results are delayed.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_external_password(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        if self.external_authenticating {
            return;
        }
        self.cancel_connection_request(cx);
        self.external_auth_gate.cancel();
        self.external_authenticating = false;
        let host_id = self
            .pending_external_password
            .take()
            .map(|target| target.host_id().clone());
        super::form::clear_input(&self.external_password_input, window, cx);
        self.clear_external_prompt_message();
        self.status = Some(
            crate::locale::text(
                "已取消外部连接请求，临时目标将随最后一个引用释放。",
                "External connection cancelled; the temporary target is released with its final lease.",
            )
            .to_string(),
        );
        if let Some(host_id) = host_id {
            cx.emit(ConnectionsEvent::ExternalTargetCancelled { host_id });
        }
        cx.notify();
    }
}

/// The input field only accepts explicit, non-empty account names that contain no control characters. The business validation process is still executed repeatedly for each use case.
fn validate_external_username(value: &str) -> Result<String, kerminal_application::AppError> {
    let username = value.trim();
    if username.is_empty() || username.chars().any(char::is_control) {
        return Err(kerminal_application::AppError::invalid(
            "外部连接用户名无效",
        ));
    }
    Ok(username.to_owned())
}

/// Only the asynchronous results of the current generation are returned to the interface. The temporary resources associated with these results are then released using RAII mechanisms.
fn take_current_external_username_result(
    expected_generation: u64,
    current_generation: u64,
    result: Result<ExternalLaunchOutcome, kerminal_application::AppError>,
) -> Option<Result<ExternalLaunchOutcome, kerminal_application::AppError>> {
    (expected_generation == current_generation).then_some(result)
}

/// Determine whether the protocols and initialization actions are paired correctly. It is not allowed to convert input data into another protocol, or to simply ignore certain parameters.
fn external_intent_supported(protocol: RemoteProtocol, intent: &ExternalLaunchIntent) -> bool {
    matches!(
        (protocol, intent),
        (
            RemoteProtocol::Ssh,
            ExternalLaunchIntent::SshTerminal { .. }
        ) | (
            RemoteProtocol::Sftp,
            ExternalLaunchIntent::SftpTransfer { .. }
        )
    )
}

/// Displays the explicit username for targets that are not registered. There is no default account,
/// and saving credentials or making temporary connections to targets is not supported. The width of
/// the card is limited by the root modal viewport. The parameters used in the dialog box for
/// external usernames/passwords ensure that masking, layout, message slots, and action areas all
/// have a consistent source.
/// @author kongweiguang
struct ExternalPromptModal<'a> {
    id: &'static str,
    title: gpui_kit::SharedString,
    subtitle: String,
    secondary_subtitle: Option<gpui_kit::SharedString>,
    input: &'a gpui_kit::Entity<gpui_kit::component::input::InputState>,
    input_disabled: bool,
    description: gpui_kit::SharedString,
    description_before_message: bool,
    message_selector: &'static str,
    message: Option<super::panel::ExternalPromptMessage>,
    cancel_id: &'static str,
    cancel_disabled: bool,
    submit_id: &'static str,
    submit_label: gpui_kit::SharedString,
    submit_disabled: bool,
    theme: ThemeTokens,
}

/// Draw a dialog box to confirm external credentials and share it with the shell. Use theme tokens
/// and `rems` for masking and width settings, to avoid having both username and password prompts
/// using the same layout or scattered hardcoded font sizes.
/// @author kongweiguang
fn render_external_prompt_modal(
    spec: ExternalPromptModal<'_>,
    on_cancel: impl Fn(&mut ConnectionsPanel, &ClickEvent, &mut Window, &mut Context<ConnectionsPanel>)
    + 'static,
    on_submit: impl Fn(&mut ConnectionsPanel, &ClickEvent, &mut Window, &mut Context<ConnectionsPanel>)
    + 'static,
    cx: &mut Context<ConnectionsPanel>,
) -> impl IntoElement {
    let theme = spec.theme;
    let description_node = div()
        .text_size(theme.text_xs)
        .text_color(theme.muted)
        .child(spec.description);
    let message_node = spec.message.map(|message| {
        let selector = spec.message_selector;
        div()
            .debug_selector(move || selector.to_owned())
            .text_size(theme.text_xs)
            .text_color(if message.is_error {
                theme.error
            } else {
                theme.muted
            })
            .child(message.text)
    });
    div()
        .id(spec.id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.dialog_scrim)
        .child(
            div()
                .w_full()
                .max_w(rems(29.375))
                .p_5()
                .flex()
                .flex_col()
                .gap_3()
                .bg(theme.panel)
                .border_1()
                .border_color(theme.accent)
                .rounded_md()
                .text_color(theme.foreground)
                .child(
                    div()
                        .text_size(theme.text_heading)
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .child(spec.title),
                )
                .child(
                    div()
                        .text_size(theme.text_sm)
                        .text_color(theme.muted)
                        .child(spec.subtitle),
                )
                .children(spec.secondary_subtitle.map(|text| {
                    div()
                        .text_size(theme.text_xs)
                        .text_color(theme.muted)
                        .child(text)
                }))
                .child(
                    Input::new(spec.input)
                        .disabled(spec.input_disabled)
                        .w_full(),
                )
                .map(|card| {
                    if spec.description_before_message {
                        card.child(description_node).children(message_node)
                    } else {
                        card.children(message_node).child(description_node)
                    }
                })
                .child(
                    div()
                        .w_full()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new(spec.cancel_id)
                                .compact()
                                .disabled(spec.cancel_disabled)
                                .label(crate::locale::text("取消", "Cancel"))
                                .on_click(cx.listener(on_cancel)),
                        )
                        .child(
                            Button::new(spec.submit_id)
                                .compact()
                                .primary()
                                .disabled(spec.submit_disabled)
                                .label(spec.submit_label)
                                .on_click(cx.listener(on_submit)),
                        ),
                ),
        )
}

/// The mask uses the application decision layer token, maintaining consistent levels with the
/// built-in color palettes for lightness and custom colors. Account editing is frozen during the
/// continuation process, and the original input remains available in case of a failure; canceling
/// still renders the request generation ineffective.
///
/// @author kongweiguang
pub(super) fn render_external_username_prompt(
    panel: &mut ConnectionsPanel,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> Option<impl IntoElement> {
    let request = panel.pending_external_username.as_ref()?;
    let address = format!("{}:{}", request.target.host, request.target.port);
    let protocol = match request.target.protocol {
        RemoteProtocol::Ssh => "SSH",
        RemoteProtocol::Sftp => "SFTP",
        _ => "Remote",
    };
    Some(render_external_prompt_modal(
        ExternalPromptModal {
            id: "connections-external-username",
            title: crate::locale::text("需要连接用户名", "Connection username required"),
            subtitle: format!("{protocol} · {address}"),
            secondary_subtitle: None,
            input: &panel.external_username_input,
            input_disabled: panel.external_username_submitting,
            description: crate::locale::text(
                "请明确输入远端登录用户名。系统不会猜测当前用户；输入前尚未创建临时连接目标。",
                "Enter the remote login username. The current account is never guessed; no temporary target exists before submission.",
            ),
            description_before_message: true,
            message_selector: "connections-external-username-message",
            message: panel.external_prompt_message.clone(),
            cancel_id: "connections-external-username-cancel",
            cancel_disabled: false,
            submit_id: "connections-external-username-submit",
            submit_label: crate::locale::text("继续", "Continue"),
            submit_disabled: panel.external_username_submitting,
            theme,
        },
        |panel, _, window, cx| panel.cancel_external_username(window, cx),
        |panel, _, window, cx| panel.submit_external_username(window, cx),
        cx,
    ))
}

/// The one-time password prompt is displayed, and it is noted that the saved credentials are only
/// used for security purposes and do not carry over from previous vaults. The width of the card is
/// limited by the root modal viewport. The mask and other confirmation elements share the same
/// theme tokens, and the dark intensity of the theme is not applied to the business view.
///
/// @author kongweiguang
pub(super) fn render_external_password_prompt(
    panel: &mut ConnectionsPanel,
    theme: ThemeTokens,
    cx: &mut Context<ConnectionsPanel>,
) -> Option<impl IntoElement> {
    let target = panel.pending_external_password.as_ref()?;
    let endpoint = &target.identity.endpoint;
    let address = format!("{}@{}:{}", endpoint.username, endpoint.host, endpoint.port);
    let classification = external_classification_text(&target.classification);
    Some(render_external_prompt_modal(
        ExternalPromptModal {
            id: "connections-external-password",
            title: crate::locale::text("外部连接需要密码", "External connection password"),
            subtitle: address,
            secondary_subtitle: Some(classification),
            input: &panel.external_password_input,
            input_disabled: panel.external_authenticating,
            description: crate::locale::text(
                "密码只进入本次进程内目标，关闭全部相关终端或文件面板后会零化。",
                "The password is held only by this process-local target and is zeroized after its terminal and file consumers release their leases.",
            ),
            description_before_message: false,
            message_selector: "connections-external-password-message",
            message: panel.external_prompt_message.clone(),
            cancel_id: "connections-external-password-cancel",
            cancel_disabled: panel.external_authenticating,
            submit_id: "connections-external-password-submit",
            submit_label: crate::locale::text("验证并继续", "Verify and continue"),
            submit_disabled: panel.external_authenticating,
            theme,
        },
        |panel, _, window, cx| panel.cancel_external_password(window, cx),
        |panel, _, window, cx| panel.submit_external_password(window, cx),
        cx,
    ))
}

/// Convert the “route classification” into a localized description that avoids misleading users regarding credentials authorization.
pub(super) fn external_classification_text(
    classification: &ExternalTargetClassification,
) -> gpui_kit::SharedString {
    match classification {
        ExternalTargetClassification::Known { .. } => crate::locale::text(
            "目标与保存的主机匹配；本次仍使用外部请求提供的认证方式。",
            "The target matches a saved host; this request still uses its own authentication method.",
        ),
        ExternalTargetClassification::RestrictedUnknown => crate::locale::text(
            "没有匹配的保存主机；继续前请核对目标地址和账号。",
            "No saved host matched; verify the target and account before continuing.",
        ),
        ExternalTargetClassification::LookupUnavailable => crate::locale::text(
            "无法完成保存主机匹配；仍需核对目标地址和账号。",
            "Saved-host matching was unavailable; verify the target and account before continuing.",
        ),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_external.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/external_prompt_support.rs"]
mod external_prompt_support;
