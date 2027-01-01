//! It is a real-time rendering engine for built-in content; resources are still held by the existing typed workpaces.
//!
//! @author kongweiguang

use gpui_kit::{AnyElement, Hsla, IntoElement, div, prelude::*, px};
use kerminal_application::{AppError, AppResult};

/// The input only carries the views that have been prepared in the existing workspace. It is not allowed to draw factory-related elements or create new resources.
pub(crate) enum BuiltinContentInput {
    Terminal {
        view: AnyElement,
        broadcast: Option<AnyElement>,
        inset: f32,
        inset_background: Hsla,
    },
    Files {
        view: AnyElement,
    },
    WorkspaceFile {
        view: AnyElement,
    },
    Commands {
        view: AnyElement,
    },
    Connections {
        view: AnyElement,
    },
    Preferences {
        view: AnyElement,
    },
    Agents {
        view: AnyElement,
    },
}

type BuiltinContentFactory = fn(BuiltinContentInput) -> AppResult<AnyElement>;

/// Page actions only indicate the overall navigation intentions; the specific focus, modal status, and tag identities are still verified and managed by the Root system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BuiltinPageRoute {
    Terminal,
    Files,
    Editor,
    Preferences,
    Commands,
    Connections,
    Agents,
    /// The transfer label must rely on the actual label at that time. It is not allowed to create or guess the transfer target based on page actions alone.
    SftpTransfer,
    /// The file tags in the workspace must be based on the actual tags at that time. It is not allowed to create or guess file tags based on page actions.
    WorkspaceFile,
}

/// The stable contribution identity is mapped to the factory responsible for actually rendering the content. The same file panel can be used as both a page element and a transmission label.
const FACTORIES: &[(&str, BuiltinContentFactory, BuiltinPageRoute)] = &[
    ("terminal", render_terminal, BuiltinPageRoute::Terminal),
    ("files", render_files, BuiltinPageRoute::Files),
    ("sftpTransfer", render_files, BuiltinPageRoute::SftpTransfer),
    ("editor", render_workspace_file, BuiltinPageRoute::Editor),
    (
        "workspaceFile",
        render_workspace_file,
        BuiltinPageRoute::WorkspaceFile,
    ),
    ("commands", render_commands, BuiltinPageRoute::Commands),
    (
        "connections",
        render_connections,
        BuiltinPageRoute::Connections,
    ),
    (
        "preferences",
        render_preferences,
        BuiltinPageRoute::Preferences,
    ),
    ("agents", render_agents, BuiltinPageRoute::Agents),
];

/// It only recognizes built-in identities. Any additional contributions will be handled by the content host for parsing and creation.
///
/// @author kongweiguang
pub(crate) fn page_route(id: &str) -> Option<BuiltinPageRoute> {
    FACTORIES
        .iter()
        .find_map(|(registered, _, route)| (*registered == id).then_some(*route))
}

/// Select the manufacturing plant based on your registered identity. If your identity or type does not match, the selection will fail explicitly.
pub(crate) fn render(id: &str, input: BuiltinContentInput) -> AppResult<AnyElement> {
    let factory = FACTORIES
        .iter()
        .find_map(|(registered, factory, _)| (*registered == id).then_some(factory))
        .ok_or_else(|| AppError::not_found("内置内容工厂不可用"))?;
    factory(input)
}

/// The terminal retains its original broadcast bar and density spacing. The physical structure
/// itself remains unchanged during runtime in the workspace. The vertical indentings are now drawn
/// using separate borders that do not overlap with the canvas, thereby avoiding the need for
/// overlapping the terminal's background color under transparent windows.
///
/// @author kongweiguang
fn render_terminal(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::Terminal {
        view,
        broadcast,
        inset,
        inset_background,
    } = input
    else {
        return Err(AppError::invalid("内置终端内容输入不匹配"));
    };
    let has_broadcast = broadcast.is_some();
    Ok(div()
        .id("active-terminal-workspace")
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex()
        .flex_col()
        .when(has_broadcast && inset > 0.0, |container| {
            container.child(
                div()
                    .w_full()
                    .h(px(inset))
                    .flex_shrink_0()
                    .bg(inset_background),
            )
        })
        .children(broadcast)
        .child(
            div()
                .id("terminal-pane-region")
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .overflow_hidden()
                .when(inset > 0.0, |region| {
                    region.child(
                        div()
                            .w_full()
                            .h(px(inset))
                            .flex_shrink_0()
                            .bg(inset_background),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(px(0.))
                        .overflow_hidden()
                        .child(view),
                )
                .when(inset > 0.0, |region| {
                    region.child(
                        div()
                            .w_full()
                            .h(px(inset))
                            .flex_shrink_0()
                            .bg(inset_background),
                    )
                }),
        )
        .into_any_element())
}

/// The file page and SFTP transmission tab share the same container. Therefore, the ownership of any existing panels remains unchanged.
fn render_files(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::Files { view } = input else {
        return Err(AppError::invalid("内置文件内容输入不匹配"));
    };
    Ok(div()
        .id("files-workspace")
        .size_full()
        .child(view)
        .into_any_element())
}

/// The editor maintains the original shared entities and dirty file gate settings. The factory is only responsible for mounting them.
fn render_workspace_file(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::WorkspaceFile { view } = input else {
        return Err(AppError::invalid("内置工作区文件内容输入不匹配"));
    };
    Ok(div()
        .id("editor-workspace")
        .size_full()
        .child(view)
        .into_any_element())
}

/// The command page retains the existing constraints regarding entities and dimensions. Actions are still processed by the original panel.
fn render_commands(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::Commands { view } = input else {
        return Err(AppError::invalid("内置命令页面输入不匹配"));
    };
    Ok(div()
        .id("commands-workspace")
        .size_full()
        .child(view)
        .into_any_element())
}

/// The connection page only mounts existing entities. Host editing and modal ownership are still managed by Root.
fn render_connections(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::Connections { view } = input else {
        return Err(AppError::invalid("内置连接页面输入不匹配"));
    };
    Ok(div()
        .id("connections-workspace")
        .size_full()
        .child(view)
        .into_any_element())
}

/// Set it to be in the modal window; retain the existing central placeholder and text content.
fn render_preferences(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::Preferences { view } = input else {
        return Err(AppError::invalid("内置设置页面输入不匹配"));
    };
    Ok(view)
}

/// The Agent session still remains in the right rail; the elements prepared by the caller are directly used in the central placeholder.
fn render_agents(input: BuiltinContentInput) -> AppResult<AnyElement> {
    let BuiltinContentInput::Agents { view } = input else {
        return Err(AppError::invalid("内置 Agent 页面输入不匹配"));
    };
    Ok(view)
}

#[cfg(test)]
#[path = "../../tests/unit/builtin_content.rs"]
mod tests;
