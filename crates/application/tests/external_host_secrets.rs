//! The host secrets are decrypted only within the specified host and field range. During testing, it is important to ensure that no unintended side effects occur due to incorrect configuration settings.
//! @author kongweiguang
use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::host_types::ExternalHostSecretService,
    plugin_settings::{PluginSecretEdit, PluginSecretRepository},
};
use kerminal_domain::{identity::HostId, plugins::PluginId};
use kerminal_plugin_protocol::ConfigurationSchema;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[derive(Default)]
struct Vault {
    values: Mutex<BTreeMap<String, (String, String)>>,
}
#[async_trait]
impl PluginSecretRepository for Vault {
    /// Test the identity of candidate binding slots, simulating the immutable references found in real Vaults.
    async fn create_setting(
        &self,
        _: &PluginId,
        path: &str,
        secret: Zeroizing<String>,
        _: CancellationToken,
    ) -> AppResult<String> {
        let reference = format!(
            "credential:kerminal-plugin:acme.example:settings:{}:00000000-0000-4000-8000-000000000000:v1",
            "a".repeat(64)
        );
        self.values
            .lock()
            .unwrap()
            .insert(reference.clone(), (path.to_owned(), secret.to_string()));
        Ok(reference)
    }
    /// Failed to read data from other slots during host identity replacement testing.
    async fn read_setting(
        &self,
        _: &PluginId,
        path: &str,
        reference: &str,
        _: CancellationToken,
    ) -> AppResult<Zeroizing<String>> {
        let values = self.values.lock().unwrap();
        let (owner, value) = values
            .get(reference)
            .ok_or_else(|| AppError::invalid("missing"))?;
        if owner != path {
            return Err(AppError::invalid("owner mismatch"));
        }
        Ok(Zeroizing::new(value.clone()))
    }
    /// The test does not utilize the common plugin API slots.
    async fn get(
        &self,
        _: &PluginId,
        _: &str,
        _: CancellationToken,
    ) -> AppResult<Option<Zeroizing<String>>> {
        unreachable!()
    }
    /// The test does not utilize the common plugin API slots.
    async fn set(
        &self,
        _: &PluginId,
        _: &str,
        _: Zeroizing<String>,
        _: CancellationToken,
    ) -> AppResult<()> {
        unreachable!()
    }
    /// The test does not utilize the common plugin API slots.
    async fn delete(&self, _: &PluginId, _: &str, _: CancellationToken) -> AppResult<bool> {
        unreachable!()
    }
    /// Testing does not involve using full cleanup methods.
    async fn delete_all(&self, _: &PluginId, _: CancellationToken) -> AppResult<()> {
        unreachable!()
    }
}

/// The new secret value is being referenced. The draft value is a read-only copy of the old value. References cannot be reused across different hosts.
#[tokio::test]
async fn host_secret_is_scoped_and_preview_does_not_write() {
    let vault = Arc::new(Vault::default());
    let schema = ConfigurationSchema::parse(br#"{"type":"object","properties":{"token":{"type":"string","minLength":3,"x-secret":true}},"required":["token"]}"#).unwrap();
    let service = ExternalHostSecretService::new(
        PluginId::parse("acme.example").unwrap(),
        schema,
        vault.clone(),
    );
    let host = HostId::new();
    let mut edits = BTreeMap::new();
    edits.insert(
        "/token".into(),
        PluginSecretEdit::Replace(Zeroizing::new("secret".into())),
    );
    let saved = service
        .prepare(
            &host,
            json!({"token":null}),
            None,
            edits,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!saved.to_string().contains("secret\""));
    let (values, secrets) = service
        .preview(
            &host,
            json!({"token":null}),
            Some(&saved),
            BTreeMap::new(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(values["token"].is_null());
    assert_eq!(secrets["/token"], "secret");
    assert_eq!(vault.values.lock().unwrap().len(), 1);
    assert!(
        service
            .preview(
                &HostId::new(),
                json!({"token":null}),
                Some(&saved),
                BTreeMap::new(),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
}

/// The removal of selected secrets only affects the current draft version. The preview cannot modify any existing candidates, nor can it reveal secrets to regular configurations.
#[tokio::test]
async fn preview_removes_optional_secret_without_writing_vault() {
    let vault = Arc::new(Vault::default());
    let schema = ConfigurationSchema::parse(
        br#"{"type":"object","properties":{"token":{"type":"string","x-secret":true}}}"#,
    )
    .unwrap();
    let service = ExternalHostSecretService::new(
        PluginId::parse("acme.example").unwrap(),
        schema,
        vault.clone(),
    );
    let host = HostId::new();
    let mut edits = BTreeMap::new();
    edits.insert(
        "/token".into(),
        PluginSecretEdit::Replace(Zeroizing::new("secret".into())),
    );
    let saved = service
        .prepare(
            &host,
            json!({"token":null}),
            None,
            edits,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut remove = BTreeMap::new();
    remove.insert("/token".into(), PluginSecretEdit::Remove);
    let (config, secrets) = service
        .preview(
            &host,
            json!({"token":null}),
            Some(&saved),
            remove,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(config.get("token").is_none());
    assert!(secrets.is_empty());
    assert_eq!(vault.values.lock().unwrap().len(), 1);
}

/// The removal of the required secret must be rejected by the schema. The original candidates can still be read by the system for purposes of cancellation.
#[tokio::test]
async fn preview_rejects_removing_required_secret() {
    let vault = Arc::new(Vault::default());
    let schema = ConfigurationSchema::parse(br#"{"type":"object","properties":{"token":{"type":"string","x-secret":true}},"required":["token"]}"#).unwrap();
    let service = ExternalHostSecretService::new(
        PluginId::parse("acme.example").unwrap(),
        schema,
        vault.clone(),
    );
    let host = HostId::new();
    let mut edits = BTreeMap::new();
    edits.insert(
        "/token".into(),
        PluginSecretEdit::Replace(Zeroizing::new("secret".into())),
    );
    let saved = service
        .prepare(
            &host,
            json!({"token":null}),
            None,
            edits,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut remove = BTreeMap::new();
    remove.insert("/token".into(), PluginSecretEdit::Remove);
    assert!(
        service
            .preview(
                &host,
                json!({"token":null}),
                Some(&saved),
                remove,
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert_eq!(vault.values.lock().unwrap().len(), 1);
}
