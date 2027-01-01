//! File permissions are displayed in accordance with POSIX standards. Actual read operations and `chmod` commands are always performed by FileService.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, Subscription, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_domain::files::{FileEndpoint, FileEntry, FileEntryKind};

pub(super) mod mode;

/// The table row supplements the POSIX file type prefixes, and uses the same set of special bit rules used by the permission editor for displaying permissions.
///
/// @author kongweiguang
pub(super) fn format_posix_mode(kind: FileEntryKind, mode: u32) -> String {
    let kind_prefix = match kind {
        FileEntryKind::Directory => 'd',
        FileEntryKind::File => '-',
        FileEntryKind::Symlink => 'l',
        FileEntryKind::Other => '?',
    };
    format!("{kind_prefix}{}", mode::format_symbolic_mode(mode))
}

/// It shares its octal formatting with the permission dialog box, but hides the internal mode module from those who don’t have access to the file panel.
///
/// @author kongweiguang
pub(super) fn format_octal_mode(mode: u32) -> String {
    mode::format_octal_mode(mode)
}

use crate::locale;

/// The input field only caches the mode that the user is currently editing. Actual permissions and available capabilities come from the current FileEntry and service responses.
pub(super) struct PermissionEditor {
    pub(super) input: Option<Entity<InputState>>,
    _subscription: Option<Subscription>,
    selected_endpoint: Option<FileEndpoint>,
    unsupported_endpoints: Vec<FileEndpoint>,
    pub(super) busy: bool,
}

impl Default for PermissionEditor {
    /// When no files are selected for the first time, the permission values are not pre-filled, thereby preventing empty metadata from being used as 0644.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            input: None,
            _subscription: None,
            selected_endpoint: None,
            unsupported_endpoints: Vec::new(),
            busy: false,
        }
    }
}

impl PermissionEditor {
    /// After obtaining the window for the first time, it’s possible to create the Kit input component. This ensures that the construction of the FilesPane doesn’t rely on the UI runtime.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_input(&mut self, window: &mut Window, cx: &mut Context<super::FilesPane>) {
        if self.input.is_some() {
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale::text(
                "八进制权限，例如 0755",
                "Octal mode, e.g. 0755",
            ))
        });
        let subscription = cx.subscribe(&input, |pane, input, event, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter {
                secondary: false,
                shift: false,
            } if pane.permission_dialog_target.is_some()
                && pane.delete_confirmation.is_none()
                && !input.read(cx).is_composing() =>
            {
                pane.confirm_global_dialog(cx);
            }
            InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
        });
        self.input = Some(input);
        self._subscription = Some(subscription);
    }

    /// Synchronize the input only when the selected endpoint changes, to avoid overwriting the user’s drafts every time the GPUI is redrawn.
    ///
    /// @author kongweiguang
    pub(super) fn sync_selection(
        &mut self,
        selected: Option<&FileEntry>,
        window: &mut Window,
        cx: &mut Context<super::FilesPane>,
    ) {
        let endpoint = selected.map(|entry| entry.endpoint.clone());
        if endpoint == self.selected_endpoint {
            return;
        }
        self.selected_endpoint = endpoint.clone();
        if let Some(input) = self.input.as_ref() {
            let value = selected
                .filter(|entry| supports_posix_mode_endpoint(&entry.endpoint))
                .and_then(|entry| entry.permissions)
                .map(mode::format_octal_mode)
                .unwrap_or_default();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    /// Return to the current draft input. The caller must perform a full range validation using `parse_octal_mode`.
    ///
    /// @author kongweiguang
    pub(super) fn value(&self, cx: &mut Context<super::FilesPane>) -> Option<String> {
        self.input
            .as_ref()
            .map(|input| input.update(cx, |state, _| state.value().to_string()))
    }

    /// Only ordinary files or directories with valid mode metadata can use chmod.
    ///
    /// @author kongweiguang
    pub(super) fn can_edit(&self, selected: Option<&FileEntry>) -> bool {
        self.can_show_editor(selected) && !self.busy
    }

    /// The editable mode input will not be displayed when there is no POSIX semantics, permission metadata, or related capabilities available.
    ///
    /// @author kongweiguang
    pub(super) fn can_show_editor(&self, selected: Option<&FileEntry>) -> bool {
        selected.is_some_and(|entry| {
            matches!(entry.kind, FileEntryKind::File | FileEntryKind::Directory)
                && supports_posix_mode_endpoint(&entry.endpoint)
                && entry.permissions.is_some()
                && !self.is_unsupported(&entry.endpoint)
        })
    }

    /// The page clearly explains why the current permissions prevent editing, rather than simply displaying a default set of permissions without any explanation.
    ///
    /// @author kongweiguang
    pub(super) fn explanation(&self, selected: Option<&FileEntry>) -> String {
        let Some(entry) = selected else {
            return locale::text(
                "选择文件或目录以查看权限。",
                "Select a file or folder to inspect permissions.",
            )
            .to_string();
        };
        if !matches!(entry.kind, FileEntryKind::File | FileEntryKind::Directory) {
            return locale::text(
                "符号链接和特殊项不在权限编辑范围内。",
                "Symlinks and special entries are not editable here.",
            )
            .to_string();
        }
        if !supports_posix_mode_endpoint(&entry.endpoint) {
            return locale::text(
                "Windows 本机权限使用 ACL；此处不读取或修改 ACL。",
                "Windows local permissions use ACLs; this view does not read or change them.",
            )
            .to_string();
        }
        if self.is_unsupported(&entry.endpoint) {
            return locale::text(
                "此位置不支持 chmod；刷新目录后可重新探测。",
                "chmod is unsupported here; refresh the directory to probe again.",
            )
            .to_string();
        }
        let Some(mode) = entry.permissions else {
            return locale::text(
                "来源未提供 POSIX 权限元数据，无法安全编辑。",
                "This source did not provide POSIX mode metadata; editing is unavailable.",
            )
            .to_string();
        };
        let mode = mode & 0o7777;
        let special = special_bits_description(mode);
        locale::text(
            format!(
                "{} · {}{}",
                mode::format_octal_mode(mode),
                mode::format_symbolic_mode(mode),
                special
            ),
            format!(
                "{} · {}{}",
                mode::format_octal_mode(mode),
                mode::format_symbolic_mode(mode),
                special
            ),
        )
        .to_string()
    }

    /// The provider has identified some unsupported restrictions related to the current object. These restrictions will be lifted after refreshing the settings. Now, the system can probe again.
    ///
    /// @author kongweiguang
    pub(super) fn mark_unsupported(&mut self, endpoint: FileEndpoint) {
        if !self.unsupported_endpoints.contains(&endpoint) {
            self.unsupported_endpoints.push(endpoint);
        }
    }

    /// When the current directory is explicitly refreshed, any cached data in that directory will be cleared. This does not affect the detection results of other hosts or paths.
    ///
    /// @author kongweiguang
    pub(super) fn clear_unsupported_in_directory(&mut self, directory: &FileEndpoint) {
        self.unsupported_endpoints
            .retain(|endpoint| super::parent_endpoint(endpoint).as_ref() != Some(directory));
    }

    /// Reset the selected snapshot. The next rendering will resume from the newly read FileEntry in real mode.
    ///
    /// @author kongweiguang
    pub(super) fn reset_selection(&mut self) {
        self.selected_endpoint = None;
    }

    /// Only complete endpoints are cached to avoid spreading object-level failures across the entire host.
    ///
    /// @author kongweiguang
    fn is_unsupported(&self, endpoint: &FileEndpoint) -> bool {
        self.unsupported_endpoints.contains(endpoint)
    }
}

/// Rejects mapping Windows native ACL values as POSIX modes, based on the file system semantics of the endpoint.
///
/// @author kongweiguang
pub(super) fn supports_posix_mode_endpoint(endpoint: &FileEndpoint) -> bool {
    match endpoint {
        FileEndpoint::Local { .. } => cfg!(target_family = "unix"),
        FileEndpoint::Remote { .. } | FileEndpoint::Container { .. } => true,
    }
}

impl super::FilesPane {
    /// Verify the complete octal draft; reject guesses when metadata is missing. If successful, it
    /// will be presented through read-back, without adding any temporary alerts. Pending requests
    /// are always marked as busy. Results are only displayed when the original generation,
    /// selection, and form are still matching, to avoid late acknowledgments that overwrite the new
    /// target. After writing permissions, read-back must re-select the original item; if it is
    /// missing, a clear alert should be retained.
    ///
    /// @author kongweiguang
    pub(super) fn apply_permissions(&mut self, cx: &mut Context<Self>) {
        let side = self.active_side;
        let Some(entry) = self.panels[side].selected.clone() else {
            self.status = Some(self.permissions.explanation(None));
            cx.notify();
            return;
        };
        if !self.permissions.can_edit(Some(&entry)) {
            self.status = Some(self.permissions.explanation(Some(&entry)));
            cx.notify();
            return;
        }
        let Some(input) = self.permissions.value(cx) else {
            self.status = Some(
                locale::text(
                    "权限输入框尚未就绪。",
                    "The permission editor is not ready.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let Some(mode) = mode::parse_octal_mode(&input) else {
            self.status = Some(
                locale::text(
                    "请输入八进制权限，例如 755、0755 或 0o4755。",
                    "Enter an octal mode, such as 755, 0755, or 0o4755.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };

        let endpoint = entry.endpoint.clone();
        let directory = self.panels[side].endpoint.clone();
        let generation = self.directory_navigation_generations[side];
        let dialog_target = self.permission_dialog_target.clone();
        let command_endpoint = endpoint.clone();
        let selected_name = entry.name.clone();
        let external_target_lease = self.external_target_lease_for_endpoint(&endpoint);
        let files = self.files.clone();
        let executor = self.executor.clone();
        self.permissions.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    let _external_target_scope = external_target_lease;
                    files.chmod(cancel, command_endpoint, mode).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.permissions.busy = false;
                    if !pane.file_action_directory_is_current(side, generation, &directory)
                        || pane.permission_dialog_target != dialog_target
                        || pane.panels[side]
                            .selected
                            .as_ref()
                            .is_none_or(|entry| entry.endpoint != endpoint)
                    {
                        cx.notify();
                        return;
                    }
                    match result {
                        Ok(()) => {
                            if pane
                                .permission_dialog_target
                                .as_ref()
                                .is_some_and(|(_, target)| target == &endpoint)
                            {
                                pane.permission_dialog_target = None;
                            }
                            pane.status = None;
                            pane.permissions.reset_selection();
                            let parent = super::parent_endpoint(&endpoint);
                            if parent.as_ref() == Some(&pane.panels[side].endpoint) {
                                pane.panels[side].pending_selection =
                                    Some(super::PendingSelection::Required(selected_name));
                                pane.load_panel(side, cx);
                            } else if pane.view_mode == super::view_mode::FilesViewMode::Tree
                                && let Some(parent) = parent
                            {
                                pane.panels[side].pending_tree_selection = Some(endpoint.clone());
                                if !pane.refresh_tree_directory(side, parent, cx) {
                                    pane.panels[side].pending_tree_selection = None;
                                    pane.load_panel(side, cx);
                                }
                            } else {
                                pane.load_panel(side, cx);
                            }
                        }
                        Err(error) => {
                            if matches!(
                                error.public_code(),
                                kerminal_application::PublicErrorCode::Unsupported
                                    | kerminal_application::PublicErrorCode::CapabilityNotSupported
                            ) {
                                pane.permissions.mark_unsupported(endpoint.clone());
                            }
                            pane.status = Some(super::localized_error(&error));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

/// Translate the POSIX special permission bits into concise descriptions. This helps users avoid having to guess the meaning of the first three digits of the mode value.
///
/// @author kongweiguang
fn special_bits_description(mode: u32) -> String {
    let mut bits: Vec<String> = Vec::new();
    if mode & 0o4000 != 0 {
        bits.push(locale::text("setuid", "setuid").to_string());
    }
    if mode & 0o2000 != 0 {
        bits.push(locale::text("setgid", "setgid").to_string());
    }
    if mode & 0o1000 != 0 {
        bits.push(locale::text("sticky", "sticky").to_string());
    }
    if bits.is_empty() {
        String::new()
    } else {
        format!(" · {}", bits.join("/"))
    }
}
