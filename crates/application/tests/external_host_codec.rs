//! Static host codecs use fixed schemas, and do not require any plugin processes to participate in configuration validation.
//! @author kongweiguang

use kerminal_application::connections::host_types::{ExternalHostCodec, HostConfigurationCodec};
use kerminal_plugin_protocol::ConfigurationSchema;

/// Both reading and writing operations follow the same schema and version, ensuring that illegal configurations cannot be bypassed during startup scans.
#[test]
fn host_configuration_uses_frozen_schema() {
    let schema = ConfigurationSchema::parse(br#"{"type":"object","properties":{"url":{"type":"string","pattern":"^https://"}},"required":["url"],"additionalProperties":false}"#).unwrap();
    let codec = ExternalHostCodec::new(schema, "acme.example").unwrap();
    let good: toml::Value = toml::from_str("url = 'https://example.com'\n").unwrap();
    let bad: toml::Value = toml::from_str("url = 'http://example.com'\n").unwrap();
    assert_eq!(codec.decode(1, &good).unwrap(), good);
    assert_eq!(codec.encode(1, &good).unwrap(), good);
    assert_eq!(codec.credential_references(1, &good).unwrap(), Some(vec![]));
    assert!(codec.decode(1, &bad).is_err());
    assert!(codec.encode(2, &good).is_err());
}

/// Even if the secret annotations are hidden within the referenced targets, the plaintext cannot be stored permanently until the vault connection is completed.
#[test]
fn secret_schema_cannot_be_persisted_without_vault() {
    let schema = ConfigurationSchema::parse(br##"{"type":"object","properties":{"token":{"$ref":"#/$defs/secret"}},"$defs":{"secret":{"type":"string","x-secret":true}}}"##).unwrap();
    let codec = ExternalHostCodec::new(schema, "acme.example").unwrap();
    let value: toml::Value = toml::from_str("token = 'must-not-be-written'\n").unwrap();
    assert!(codec.encode(1, &value).is_err());
}

/// Static scanning only accepts the Vault references provided by the current plugin. Additionally, the schema validation for regular fields is still performed.
#[test]
fn secret_reference_is_validated_without_decrypting() {
    let schema = ConfigurationSchema::parse(br#"{"type":"object","properties":{"token":{"type":"string","minLength":4,"x-secret":true},"url":{"type":"string","pattern":"^https://"}},"required":["token","url"]}"#).unwrap();
    let codec = ExternalHostCodec::new(schema, "acme.example").unwrap();
    let reference = format!(
        "credential:kerminal-plugin:acme.example:settings:{}:00000000-0000-4000-8000-000000000000:v1",
        "a".repeat(64)
    );
    let good: toml::Value = toml::from_str(&format!(
        "token = '{reference}'\nurl = 'https://example.com'\n"
    ))
    .unwrap();
    assert_eq!(codec.decode(1, &good).unwrap(), good);
    assert_eq!(
        codec
            .credential_references(1, &good)
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    let other: toml::Value = toml::from_str(&format!(
        "token = '{}'\nurl = 'https://example.com'\n",
        reference.replace("acme.example", "other.example")
    ))
    .unwrap();
    assert!(codec.decode(1, &other).is_err());
}
