//! Initial command semantics for SSH sessions; structured process arguments preserve argv boundaries.
//!
//! @author kongweiguang

use std::fmt;

/// Describes the initial action to execute after the SSH PTY is established, without splicing an interpreter command at the domain layer.
///
/// `Shell` preserves the shell text semantics the caller explicitly provides; `Process` preserves the program and argument boundaries,
/// safely encoded by the SSH adapter per the connection confirmed dialect. Debug does not output command data, avoiding external arguments or
/// shell content entering diagnostic logs.
///
/// @author kongweiguang
#[derive(Clone, Eq, PartialEq)]
pub enum SshInitialCommand {
    /// The remote shell text explicitly chosen by the caller.
    Shell(String),
    /// Structured remote program invocation; the adapter is responsible for rejecting an empty program or an unsafely encodable dialect.
    Process { program: String, args: Vec<String> },
}

impl fmt::Debug for SshInitialCommand {
    /// Shows only the command form and argument count, avoiding logs leaking shell text or argv content.
    ///
    /// @author kongweiguang
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shell(_) => formatter.debug_tuple("Shell").field(&"[redacted]").finish(),
            Self::Process { args, .. } => formatter
                .debug_struct("Process")
                .field("program", &"[redacted]")
                .field("argument_count", &args.len())
                .finish(),
        }
    }
}
