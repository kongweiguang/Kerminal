//! Sidecar entry for the plugin performance flood fixture.
//! @author kongweiguang

include!("../../../../support/sidecars/protocol.rs");
mod plugin {
    use super::*;
    include!("../../../../support/sidecars/performance_impl.rs");
}
