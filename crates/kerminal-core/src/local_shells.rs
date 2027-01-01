//! Application port and stable candidate descriptions for local shell discovery.
//!
//! @author kongweiguang

use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{AppError, AppResult};

const MAX_CANDIDATE_ID_CHARS: usize = 128;
const MAX_DISPLAY_NAME_CHARS: usize = 160;
const MAX_CANDIDATE_ARGUMENTS: usize = 16;
/// Bounds the discovery port's return size so a misbehaving adapter cannot feed an unbounded list into the form.
pub const MAX_LOCAL_SHELL_CANDIDATES: usize = 32;

/// An installed shell selectable by local host profiles; identity does not depend on the local install path.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct LocalShellCandidate {
    id: String,
    display_name: String,
    program: OsString,
    args: Vec<OsString>,
}

impl LocalShellCandidate {
    /// Constrain candidate identity, copy, and argv counts before cross-layer exposure, so the UI never absorbs uncontrolled directory scan results.
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        program: OsString,
        args: Vec<OsString>,
    ) -> AppResult<Self> {
        let id = id.into();
        let display_name = display_name.into();
        if id.is_empty()
            || id.len() > MAX_CANDIDATE_ID_CHARS
            || !id
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-_:".contains(character))
        {
            return Err(AppError::invalid("本地 Shell 候选身份无效"));
        }
        if display_name.trim().is_empty()
            || display_name.chars().count() > MAX_DISPLAY_NAME_CHARS
            || display_name.chars().any(char::is_control)
        {
            return Err(AppError::invalid("本地 Shell 候选名称无效"));
        }
        if !Path::new(&program).is_absolute() || args.len() > MAX_CANDIDATE_ARGUMENTS {
            return Err(AppError::invalid("本地 Shell 候选启动参数无效"));
        }

        Ok(Self {
            id,
            display_name,
            program,
            args,
        })
    }

    /// Match the UI's current selection by stable identifier, so install path changes do not drift candidate identity.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// First initialization and rescan share persistent IDs; install path changes or user renames never create duplicate templates.
    /// @author kongweiguang
    pub fn standard_profile_id(&self) -> String {
        let mut id = String::from("standard-");
        for byte in Sha256::digest(self.id.as_bytes()) {
            use std::fmt::Write as _;
            let _ = write!(&mut id, "{byte:02x}");
        }
        id
    }

    /// Return localized candidate names suitable for list display; the executable path is never used as the title.
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    /// Return lossless system paths for profile draft backfill; the UI keeps a manual input entry for values inexpressible as text.
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    /// Return the arguments the shell itself needs; callers must not concatenate them into a command string.
    pub fn args(&self) -> &[OsString] {
        &self.args
    }
}

/// Only inspect installation metadata and honor cancellation; adapters must not start shells or user startup scripts just to discover candidates.
pub trait LocalShellDiscovery: Send + Sync + 'static {
    /// Return a stable, bounded candidate list; the cancellation token is read between batches of file checks while scanning paths.
    fn discover(&self, cancellation: &CancellationToken) -> AppResult<Vec<LocalShellCandidate>>;
}

#[cfg(test)]
#[path = "../tests/unit/local_shells_contract.rs"]
mod tests;
