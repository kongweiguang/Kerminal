//! Sidecar entry for the hundred-thousand-row list fixture.
//! @author kongweiguang

include!("../../../../support/sidecars/protocol.rs");
mod plugin {
    use super::*;
    include!("../../../../support/sidecars/list_impl.rs");
}
