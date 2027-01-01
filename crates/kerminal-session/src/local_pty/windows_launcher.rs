//! Environment adaptation for executable discovery in the Windows local PTY.
//!
//! @author kongweiguang

use std::ffi::OsString;

use portable_pty::CommandBuilder;

/// Pins the PATH/PATHEXT actually chosen by the application process onto the builder, preventing portable-pty's registry merge from changing the discovery order.
///
/// Missing values explicitly remove registry-merge results; the target/startup environment can still override this baseline with the established precedence.
///
/// @author kongweiguang
pub(super) fn set_command_search_environment(
    command: &mut CommandBuilder,
    path: Option<OsString>,
    pathext: Option<OsString>,
) {
    match path {
        Some(path) => command.env("PATH", path),
        None => command.env_remove("PATH"),
    }
    match pathext {
        Some(pathext) => command.env("PATHEXT", pathext),
        None => command.env_remove("PATHEXT"),
    }
}
