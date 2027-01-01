//! Drag and drop the original session onto the SSH canvas, enter the entities and OSC 7 directory, and then pass it to the existing transmission service.
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use gpui_kit::{
    AnyElement, Context, Entity, ExternalPaths, IntoElement as _, KeyDownEvent, ParentElement as _,
    Styled as _, Window,
    component::{
        Disableable as _, IconName, WindowExt as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px,
};
use kerminal_application::{
    AppError, platform::external_launch::ExternalTargetLease, sessions::UiSessionBinding,
    transfers::TransferOrigin,
};
use kerminal_domain::{
    connections::RemoteShellDialect,
    files::{ConflictPolicy, FileEndpoint, FileEntryKind, TransferKind, TransferRequest},
    identity::{HostId, PaneId},
    sessions::{SessionOwner, SessionTarget},
};
use kerminal_terminal::input::TerminalInputEvent;

use super::{RootView, pane_input::PaneTerminalInputHandler};
use crate::{
    features::terminal_tools::TerminalToolsView, shell_arguments::quote_shell_argument,
    theme::ThemeTokens,
};

const MAX_SSH_DROP_PATHS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SshDropChoice {
    Insert,
    Upload,
    Unavailable,
}

/// To upload files, both the current directory and the service must be available. The insertion path does not depend on the remote directory.
///
/// @author kongweiguang
fn drop_choice(upload: bool, has_directory: bool, has_services: bool) -> SshDropChoice {
    if !upload {
        SshDropChoice::Insert
    } else if has_directory && has_services {
        SshDropChoice::Upload
    } else {
        SshDropChoice::Unavailable
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_ssh_file_drop_wp3b.rs"]
mod tests;

/// The preparation of files may involve reconnects; it is necessary to confirm the session owner and generation again before each insertion.
///
/// @author kongweiguang
async fn ensure_ssh_drop_binding(
    sessions: &dyn kerminal_application::sessions::SessionService,
    binding: &UiSessionBinding,
) -> kerminal_application::AppResult<()> {
    let context = sessions
        .terminal_command_context(binding.session_id.clone())
        .await?;
    if context.session_id != binding.session_id
        || context.owner != binding.owner
        || context.session_generation != binding.session_generation
    {
        return Err(AppError::conflict("终端已重连，剩余文件未入队"));
    }
    Ok(())
}

/// The path must be a secure Unicode string, and it should use the actual shell dialect referenced in the session. It cannot be guessed based on the local platform.
///
/// @author kongweiguang
fn quote_dropped_paths(
    paths: &ExternalPaths,
    dialect: RemoteShellDialect,
) -> Result<String, &'static str> {
    let mut quoted = Vec::with_capacity(paths.paths().len());
    for path in paths.paths() {
        let text = path.to_str().ok_or("拖入的路径不是有效 Unicode。")?;
        if text.chars().any(char::is_control) {
            return Err("拖入的路径含控制字符。");
        }
        quoted.push(
            quote_shell_argument(text, dialect).ok_or("无法确认远端 shell 方言，路径未插入。")?,
        );
    }
    Ok(quoted.join(" "))
}

/// Bubbles retain their identity, directory information, and temporary connection leases during the drag-and-drop process. Once selected, users cannot switch to another panel.
pub(super) struct PendingSshDrop {
    binding: UiSessionBinding,
    input: Entity<PaneTerminalInputHandler>,
    tools: Entity<TerminalToolsView>,
    paths: ExternalPaths,
    host_id: HostId,
    pane_id: PaneId,
    cwd: Option<String>,
    dialect: RemoteShellDialect,
    lease: Option<ExternalTargetLease>,
}

/// Create canvas callbacks using fixed-input entities, thereby avoiding dependencies on SSH services or complex calculations at the component level.
///
/// @author kongweiguang
#[allow(
    clippy::arc_with_non_send_sync,
    reason = "画布回调接口使用 Arc，GPUI 实体只能在窗口线程访问"
)]
pub(super) fn handler(
    root: gpui_kit::WeakEntity<RootView>,
    input: Entity<PaneTerminalInputHandler>,
    tools: Entity<TerminalToolsView>,
) -> crate::terminal_canvas::ExternalFileDropHandler {
    crate::terminal_canvas::ExternalFileDropHandler::Remote(Arc::new(
        move |paths, binding, window, app| {
            let Some(root) = root.upgrade() else {
                return;
            };
            root.update(app, |root, cx| {
                root.begin_ssh_drop(
                    paths.clone(),
                    binding.clone(),
                    input.clone(),
                    tools.clone(),
                    window,
                    cx,
                )
            });
        },
    ))
}

impl RootView {
    /// When dragging and dropping, first focus on the original canvas and freeze the OSC 7 directory. If the directory is missing, only the upload function will be disabled, but it will not affect the path insertion.
    ///
    /// @author kongweiguang
    fn begin_ssh_drop(
        &mut self,
        paths: ExternalPaths,
        binding: UiSessionBinding,
        input: Entity<PaneTerminalInputHandler>,
        tools: Entity<TerminalToolsView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.paths().is_empty()
            || paths.paths().len() > MAX_SSH_DROP_PATHS
            || window.has_active_dialog(cx)
            || window.has_active_prompt()
        {
            self.status = Some(crate::locale::text(
                "文件拖放不可用或数量超过上限。",
                "The drop is unavailable or contains too many paths.",
            ));
            cx.notify();
            return;
        }
        if !self.focus_terminal_canvas_target(&binding, input.clone(), tools.clone(), window, cx) {
            return;
        }
        self.cancel_quick_select_for_session(&binding.session_id, cx);
        self.cancel_keyboard_copy_for_session(&binding.session_id, cx);
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return;
        };
        let Some(pane) = self.workspace_runtime.pane(pane_id) else {
            return;
        };
        let Some(SessionTarget::Ssh(target)) = pane.target.as_ref() else {
            return;
        };
        let host_id = target.host_id.clone();
        let lease = pane.external_lease.clone();
        let cwd = self
            .terminal_snapshot_for_binding(&binding)
            .and_then(|snapshot| snapshot.current_working_directory.as_deref())
            .map(str::to_owned);
        let dialect = self
            .terminal_command_contexts
            .get(&binding.session_id)
            .filter(|cached| cached.binding == binding)
            .map(|cached| cached.context.shell_dialect)
            .unwrap_or(RemoteShellDialect::Unknown);
        let pane_id = pane_id.clone();
        self.pending_ssh_drop = Some(PendingSshDrop {
            binding,
            input,
            tools,
            paths,
            host_id,
            pane_id,
            cwd,
            dialect,
            lease,
        });
        self.refresh_transient_terminal(cx);
    }

    /// Bubbles should be placed only within the original split pane. They should have fixed sizes and share the same theme to avoid covering other split panes or causing layout jitter.
    ///
    /// @author kongweiguang
    pub(super) fn render_ssh_drop_overlay(
        &self,
        binding: &UiSessionBinding,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pending = self
            .pending_ssh_drop
            .as_ref()
            .filter(|pending| &pending.binding == binding)?;
        let can_upload = drop_choice(
            true,
            pending.cwd.is_some(),
            self.services.files.is_some() && self.services.transfers.is_some(),
        ) == SshDropChoice::Upload;
        let theme = ThemeTokens::current(window, cx);
        let cancel = crate::locale::text("取消", "Cancel");
        let overlay = div()
            .id("ssh-file-drop-actions")
            .absolute()
            .top(theme.metrics.gap)
            .right(theme.metrics.gap)
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.floating_surface)
            .shadow_lg()
            .on_key_down(cx.listener(|root, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key.eq_ignore_ascii_case("escape") {
                    root.cancel_ssh_drop(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("ssh-drop-insert")
                            .compact()
                            .outline()
                            .label(crate::locale::text("插入路径", "Insert paths"))
                            .on_click(cx.listener(|root, _, window, cx| {
                                root.finish_ssh_drop(false, window, cx)
                            })),
                    )
                    .child(
                        Button::new("ssh-drop-upload")
                            .compact()
                            .outline()
                            .disabled(!can_upload)
                            .label(crate::locale::text(
                                "上传到当前目录",
                                "Upload to current directory",
                            ))
                            .on_click(cx.listener(|root, _, window, cx| {
                                root.finish_ssh_drop(true, window, cx)
                            })),
                    )
                    .child(
                        Button::new("ssh-drop-cancel")
                            .compact()
                            .ghost()
                            .icon(IconName::Close)
                            .w(px(22.))
                            .h(px(22.))
                            .accessibility_label(cancel.clone())
                            .tooltip(cancel)
                            .on_click(cx.listener(|root, _, window, cx| {
                                root.cancel_ssh_drop(window, cx);
                            })),
                    ),
            )
            .when_some(pending.cwd.as_ref(), |overlay, cwd| {
                overlay.child(
                    div()
                        .max_w(px(320.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(theme.muted)
                        .text_size(theme.text_xs)
                        .child(cwd.clone()),
                )
            })
            .when(pending.cwd.is_none(), |overlay| {
                overlay.child(
                    div()
                        .text_color(theme.muted)
                        .text_size(theme.text_xs)
                        .child(crate::locale::text(
                            "当前目录不可用，仍可插入路径。",
                            "Current directory unavailable; paths can still be inserted.",
                        )),
                )
            });
        Some(overlay.into_any_element())
    }

    /// Both “Escape” and explicit cancellation only close the current bubble and return the focus to the original terminal.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_ssh_drop(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(pending) = self.pending_ssh_drop.take() else {
            return false;
        };
        if self.logical_focused_pane_binding(cx).as_ref() == Some(&pending.binding) {
            let _ = self.focus_terminal_canvas_target(
                &pending.binding,
                pending.input,
                pending.tools,
                window,
                cx,
            );
        }
        self.refresh_transient_terminal(cx);
        true
    }

    /// The Escape function is only interpreted as “close” when the source panel still holds a current bubble. After the switch occurs, any old projections are discarded immediately.
    ///
    /// @author kongweiguang
    pub(super) fn ssh_drop_belongs_to(&mut self, binding: &UiSessionBinding) -> bool {
        if self
            .pending_ssh_drop
            .as_ref()
            .is_some_and(|pending| &pending.binding != binding)
        {
            self.pending_ssh_drop = None;
        }
        self.pending_ssh_drop.is_some()
    }

    /// Discard old bubbles immediately when closing or reconnecting; the late button no longer holds the target of any other pane.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_ssh_drop(
        &mut self,
        session_id: &kerminal_domain::identity::SessionId,
    ) {
        if self
            .pending_ssh_drop
            .as_ref()
            .is_some_and(|pending| &pending.binding.session_id == session_id)
        {
            self.pending_ssh_drop = None;
        }
    }

    /// After clicking, re-verify the input entity, session, and target directory. Asynchronous transmission only submits the fixed target selected by the user.
    ///
    /// @author kongweiguang
    fn finish_ssh_drop(&mut self, upload: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_ssh_drop.take() else {
            return;
        };
        let current = self.logical_focused_pane_binding(cx).as_ref() == Some(&pending.binding)
            && self.terminal_view_bindings.get(&pending.binding.session_id)
                == Some(&pending.binding)
            && self.workspace_runtime.session_for_pane(&pending.pane_id)
                == Some(&pending.binding.session_id)
            && self.focus_terminal_canvas_target(
                &pending.binding,
                pending.input.clone(),
                pending.tools.clone(),
                window,
                cx,
            );
        if !current {
            self.status = Some(crate::locale::text(
                "终端目标已变化，文件未处理。",
                "The terminal target changed; the files were not processed.",
            ));
        } else if drop_choice(
            upload,
            pending.cwd.is_some(),
            self.services.files.is_some() && self.services.transfers.is_some(),
        ) == SshDropChoice::Unavailable
        {
            self.status = Some(crate::locale::text(
                "当前目录或上传服务不可用。",
                "The current directory or upload service is unavailable.",
            ));
        } else if upload {
            let current_cwd = self
                .terminal_snapshot_for_binding(&pending.binding)
                .and_then(|snapshot| snapshot.current_working_directory.as_deref());
            if current_cwd != pending.cwd.as_deref() || pending.cwd.is_none() {
                self.status = Some(crate::locale::text(
                    "当前目录已变化或不可用，请重新拖放。",
                    "The current directory changed or is unavailable; drop the files again.",
                ));
            } else {
                self.enqueue_ssh_drop(pending, cx);
            }
        } else {
            match quote_dropped_paths(&pending.paths, pending.dialect) {
                Ok(text) => {
                    let accepted = pending.input.update(cx, |input, cx| {
                        input.emit_input_event(TerminalInputEvent::Paste(text), cx)
                    });
                    if !accepted {
                        self.status = Some(crate::locale::text(
                            "终端输入已失效，路径未插入。",
                            "Terminal input is unavailable; paths were not inserted.",
                        ));
                    }
                }
                Err(message) => self.status = Some(message.into()),
            }
        }
        self.refresh_transient_terminal(cx);
    }

    /// The system will check the file types in the background, and create a corresponding queue task for each file. Files with conflicts will be renamed by default, while those that fail will be reported as such.
    ///
    /// @author kongweiguang
    fn enqueue_ssh_drop(&mut self, pending: PendingSshDrop, cx: &mut Context<Self>) {
        let (Some(files), Some(transfers), Some(cwd)) = (
            self.services.files.clone(),
            self.services.transfers.clone(),
            pending.cwd.clone(),
        ) else {
            return;
        };
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let binding = pending.binding.clone();
        let callback_binding = binding.clone();
        let paths = pending.paths.paths().to_vec();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    let directory = FileEndpoint::remote(pending.host_id, &cwd)
                        .map_err(|_| AppError::invalid("远端目录无效"))?;
                    let mut seen = HashSet::new();
                    let mut queued = 0usize;
                    let mut failure = None;
                    for path in paths {
                        if cancel.is_cancelled() {
                            failure = Some("文件上传准备已取消".to_owned());
                            break;
                        }
                        if !seen.insert(path.clone()) {
                            continue;
                        }
                        if let Err(error) =
                            ensure_ssh_drop_binding(sessions.as_ref(), &binding).await
                        {
                            failure = Some(error.public_message().to_owned());
                            break;
                        }
                        let source = match files
                            .inspect_local_transfer_source(cancel.child_token(), path)
                            .await
                        {
                            Ok(source) => source,
                            Err(error) => {
                                failure = Some(error.public_message().to_owned());
                                break;
                            }
                        };
                        let kind = match source.kind {
                            FileEntryKind::File => TransferKind::File,
                            FileEntryKind::Directory => TransferKind::Directory,
                            _ => {
                                failure = Some("只支持普通文件和目录".to_owned());
                                break;
                            }
                        };
                        let destination = match directory.join_name(&source.name) {
                            Ok(destination) => destination,
                            Err(_) => {
                                failure = Some("文件名不能用于远端目录".to_owned());
                                break;
                            }
                        };
                        if let Err(error) =
                            ensure_ssh_drop_binding(sessions.as_ref(), &binding).await
                        {
                            failure = Some(error.public_message().to_owned());
                            break;
                        }
                        let request = TransferRequest {
                            source: source.endpoint,
                            destination,
                            kind,
                            conflict_policy: ConflictPolicy::Rename,
                            idle_timeout_seconds: None,
                        };
                        match transfers
                            .enqueue_for_origin(
                                request,
                                TransferOrigin::TerminalPane(pending.pane_id.clone()),
                                pending.lease.as_ref(),
                            )
                            .await
                        {
                            Ok(_) => queued += 1,
                            Err(error) => {
                                failure = Some(error.public_message().to_owned());
                                break;
                            }
                        }
                    }
                    Ok((queued, failure))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root
                    .terminal_view_bindings
                    .get(&callback_binding.session_id)
                    != Some(&callback_binding)
                {
                    return;
                }
                root.status = Some(match result {
                    Ok((queued, Some(error))) => format!("已加入 {queued} 项传输；{error}").into(),
                    Ok((queued, None)) => crate::locale::text(
                        format!("已加入 {queued} 项上传任务。"),
                        format!("Queued {queued} upload tasks."),
                    ),
                    Err(error) => error.public_message().to_owned().into(),
                });
                cx.notify();
            });
        })
        .detach();
    }
}
