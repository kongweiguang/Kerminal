//! Compare the host's domain identity with the SDK list for verification, ensuring that both sides
//! maintain consistent names and syntax. This test only relies on existing workspace dependencies
//! and does not require borrowing a SDK domain crate.
//! @author kongweiguang

use serde_json::{Value, json};

use kerminal_core::model::plugins::PluginId;
use kerminal_plugin_protocol::{ManifestPolicy, ProtocolError, parse_manifest};

/// Use the legal samples from the warehouse as a basis for rewriting the identity information. This ensures that ineffective samples won’t be recognized due to discrepancies in other fields.
fn manifest_with_id(id: &str) -> Value {
    let mut manifest: Value = serde_json::from_slice(include_bytes!(
        "../../../tests/fixtures/plugins/manifests/valid.json"
    ))
    .unwrap();
    manifest["id"] = json!(id);
    // The value of “publisher” must be consistent with the first piece of the ID. Otherwise, the sample will be rejected due to mismatch in the “publisher” field, and the rules for handling retained names will not be applicable.
    let publisher = id.split('.').next().unwrap_or(id);
    manifest["publisher"] = json!(publisher);
    manifest
}

/// The entry point for parsing the SDK list is shared between the installer and the host. The agent uses it to build the market interface, and this process must be synchronized with the host.
fn sdk_accepts(id: &str) -> bool {
    parse_manifest(
        &serde_json::to_vec(&manifest_with_id(id)).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .is_ok()
}

/// The retention name and syntax belong to the identity layer, and have nothing to do with source
/// trust. It’s recommended to examine them using the Official policy separately, to avoid
/// misinterpreting `kerminal.*` as an issue related to identity rules, due to it being blocked by
/// the official namespace policies.
fn sdk_identity_accepts(id: &str) -> bool {
    parse_manifest(
        &serde_json::to_vec(&manifest_with_id(id)).unwrap(),
        ManifestPolicy::Official,
    )
    .is_ok()
}

/// The rejection for official namespace assignments must come from the policy branch itself. If the
/// rejection is based on incorrect error locations or causes, then the test will fail in other
/// fields or with reserved names, resulting in a false positive.
fn sdk_third_party_policy_rejection(id: &str) -> bool {
    matches!(
        parse_manifest(
            &serde_json::to_vec(&manifest_with_id(id)).unwrap(),
            ManifestPolicy::ThirdParty,
        ),
        Err(ProtocolError::Invalid { location, reason })
            if location == "manifest.id" && reason.contains("官方命名空间")
    )
}

/// The construction of the gate that directly reuses the host's stored identity is the reference standard.
fn host_accepts(id: &str) -> bool {
    PluginId::parse(id).is_ok()
}

#[test]
/// The official namespace is used for determining trust sources. It does not overlap with the
/// reserved names or syntax-related identity rules. `kerminal` is not considered a device name.
/// Both the domain and SDK identity layers accept `kerminal.con`. This also meets the requirements
/// of the Official policy. Only ThirdParty entities will be rejected due to policy violations.
/// Moreover, such rejections must come from the `manifest.id` official namespace, rather than being
/// caused by reserved names or other fields failing first.
fn official_namespace_ids_pass_identity_on_both_sides() {
    for id in ["kerminal.con", "kerminal.notes"] {
        assert!(host_accepts(id), "host official namespace: {id}");
        assert!(sdk_identity_accepts(id), "sdk identity accepts: {id}");
        assert!(
            sdk_third_party_policy_rejection(id),
            "sdk third-party policy rejects: {id}"
        );
    }
}

#[test]
/// The host and SDK for Windows only consider the segment before the first dot when retaining device names. Therefore, the determination must be consistent for each sample.
fn reserved_device_names_are_rejected_identically_on_both_sides() {
    let reserved = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9", "conin$",
        "conout$",
    ];
    for publisher in reserved {
        let id = format!("{publisher}.notes");
        assert!(!host_accepts(&id), "host reserved: {id}");
        assert!(!sdk_accepts(&id), "sdk reserved: {id}");
    }
}

#[test]
/// The naming of the host status file will conflict with the contents of the `plugins/<id>` directory. Both sides must refuse this request.
fn host_state_file_names_are_rejected_identically_on_both_sides() {
    for id in [
        "state.toml",
        "state.json",
        "state-recovery-1.json",
        "state-recovery-abort.json",
        "state-recovery-.json",
    ] {
        assert!(!host_accepts(id), "host state file: {id}");
        assert!(!sdk_accepts(id), "sdk state file: {id}");
    }
}

#[test]
/// Names that are retained only include those that start with a dot. Devices with names ending in
/// “name” or those that serve merely as prefixes remain valid. Names that appear on either side of
/// the list but are not actually included in the list (e.g., com0) cannot be further restricted by
/// either side.
fn legal_ids_near_reserved_names_are_accepted_identically_on_both_sides() {
    for id in [
        "acme.notes",
        "acme.con",
        "acme.aux",
        "acme.com1",
        "acme.lpt9",
        "console.notes",
        "auxiliary.notes",
        "null-safe.notes",
        "companion.notes",
        "com0.notes",
        "lpt0.notes",
        "stateless.json",
        "state-recovery.json",
    ] {
        assert!(host_accepts(id), "host legal: {id}");
        assert!(sdk_accepts(id), "sdk legal: {id}");
    }
}

#[test]
/// The syntax boundaries (length, character set, number of segments) are shared between both sides; any differences must arise from rules related to reserved names.
fn syntax_boundaries_are_judged_identically_on_both_sides() {
    let cases = [
        ("a.b", false),              // The segment length is less than 2.
        ("ab.cd", true),             // Take the smallest length of both segments.
        ("acme.notes.extra", false), // More than two paragraphs
        ("notes", false),            // Lack of point separators
        ("Acme.notes", false),       // Capitalize to enter the identity.
        ("acme.Notes", false),       // The name should be in uppercase letters.
        ("-cme.notes", false), // The first character of the publisher name cannot be a hyphen.
        ("acme.-otes", false), // The first character of the name cannot be a hyphen.
        ("acm3.n0tes", true),  // It’s legal to start a number in this way.
        ("acme_n.notes", false), // Underscores are not included in the identity character set.
        ("con$$.notes", false), // $ is not part of the identity character set.
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.notes", true), // The publisher field should contain up to 39 characters.
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.notes", false), // Publisher exceeds 39 characters.
        (
            "acme.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            true,
        ), // The maximum length of the name field is 63 characters.
        (
            "acme.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            false,
        ), // The name exceeds 63 characters.
    ];
    for (id, expected) in cases {
        assert_eq!(host_accepts(id), expected, "host: {id}");
        assert_eq!(sdk_accepts(id), expected, "sdk: {id}");
    }
}
