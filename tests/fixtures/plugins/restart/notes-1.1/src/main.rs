//! Workspace notes Sidecar entry; business logic is shared with the other generation, version injected from the build manifest.
//! @author kongweiguang

include!("../../../../../support/sidecars/protocol.rs");
include!("../../../../../support/sidecars/note_text.rs");
mod plugin {
    use super::*;
    include!("../../../../../support/sidecars/notes_impl.rs");
}
