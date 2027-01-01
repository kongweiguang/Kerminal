//! Persistence compatibility contract for opaque identifiers.
//!
//! @author kongweiguang

use kerminal_core::model::identity::{
    AgentSessionId, HostId, PaneId, SessionId, TabId, TransferId,
};

/// Old host IDs parse as-is; path escaping is handled by the file repository rather than the domain ID type.
#[test]
fn parses_opaque_ids_without_uuid_or_path_normalization() {
    let original = "legacy:group/host\\alias";
    let host_id = HostId::parse(original).expect("opaque id should remain readable");

    assert_eq!(host_id.as_str(), original);
    assert_eq!(host_id.to_string(), original);
}

/// All session, view, and transfer IDs are represented as JSON strings, keeping the contract of existing data structures.
#[test]
fn all_identity_types_roundtrip_as_strings() {
    let ids = [
        serde_json::to_string(&SessionId::new()).unwrap(),
        serde_json::to_string(&PaneId::new()).unwrap(),
        serde_json::to_string(&TabId::new()).unwrap(),
        serde_json::to_string(&AgentSessionId::new()).unwrap(),
        serde_json::to_string(&TransferId::new()).unwrap(),
    ];

    assert!(
        ids.iter()
            .all(|value| value.starts_with('"') && value.ends_with('"'))
    );
    assert!(serde_json::from_str::<SessionId>(&ids[0]).is_ok());
}

/// Rejects only empty values or control characters that cannot be safely transmitted, not losing valid historical identifiers.
#[test]
fn rejects_empty_and_control_characters() {
    assert!(HostId::parse("").is_err());
    assert!(HostId::parse("host\nname").is_err());
}
