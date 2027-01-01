//! Reference format and value objects for encrypted connection credentials.
//!
//! @author kongweiguang

use std::{error::Error, fmt};

use crate::model::{connections::CredentialRef, identity::HostId};

const REF_PREFIX: &str = "credential:kerminal";
const REF_VERSION: &str = "v1";
const MAX_COMPONENT_CHARS: usize = 128;

/// Protocol context a credential belongs to; uses a validated newtype while preserving the legacy extension kind.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct CredentialKind(String);

/// target or jump-N scope, preventing a jump host secret from being bound to the wrong connection layer.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct CredentialScope(String);

/// Key material class, used to validate the reference and select the zeroizing decryption result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CredentialMaterial {
    Password,
    PrivateKey,
    KeyPassphrase,
}

/// Verified decomposition of the legacy secret-ref structure; the original reference itself still keeps Debug redaction.
#[derive(Clone, Eq, PartialEq)]
pub struct CredentialReference {
    reference: CredentialRef,
    kind: CredentialKind,
    host_id: HostId,
    scope: CredentialScope,
    material: CredentialMaterial,
}

/// Reference format errors keep a static description, not echoing the host id, scope, or reference content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialReferenceError {
    InvalidComponent,
    InvalidFormat,
    InvalidHostId,
    InvalidMaterial,
}

impl CredentialKind {
    /// Accepts the legacy extension protocol name while rejecting reference delimiters and control characters that may enter diagnostics.
    pub fn parse(value: &str) -> Result<Self, CredentialReferenceError> {
        validate_component(value)?;
        Ok(Self(value.to_owned()))
    }

    /// Provides the stable legacy reference component, without case-normalizing the protocol name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl CredentialScope {
    /// Builds a target-level credential scope.
    pub fn target() -> Self {
        Self("target".to_owned())
    }

    /// Builds a legacy jump-N scope; the index is stored in the original jump-chain order.
    pub fn jump(index: u32) -> Self {
        Self(format!("jump-{index}"))
    }

    /// Parses a persisted extension scope and preserves its original spelling.
    pub fn parse(value: &str) -> Result<Self, CredentialReferenceError> {
        validate_component(value)?;
        Ok(Self(value.to_owned()))
    }

    /// Returns the stable scope component in the legacy reference.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl CredentialMaterial {
    /// Returns the material name used in the legacy reference.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::PrivateKey => "private-key",
            Self::KeyPassphrase => "key-passphrase",
        }
    }

    /// Parses only the material values used by the legacy version, avoiding passing an unknown material to SSH/RDP as a password.
    pub fn parse(value: &str) -> Result<Self, CredentialReferenceError> {
        match value {
            "password" => Ok(Self::Password),
            "private-key" => Ok(Self::PrivateKey),
            "key-passphrase" => Ok(Self::KeyPassphrase),
            _ => Err(CredentialReferenceError::InvalidMaterial),
        }
    }
}

impl CredentialReference {
    /// Generates an opaque reference still compatible with v0.3.45 from typed identity components.
    pub fn new(
        kind: CredentialKind,
        host_id: HostId,
        scope: CredentialScope,
        material: CredentialMaterial,
    ) -> Result<Self, CredentialReferenceError> {
        validate_component(host_id.as_str())?;
        let value = format!(
            "{REF_PREFIX}:{}:{}:{}:{}:{REF_VERSION}",
            kind.as_str(),
            host_id.as_str(),
            scope.as_str(),
            material.as_str()
        );
        Self::parse(CredentialRef::new(value).map_err(|_| CredentialReferenceError::InvalidFormat)?)
    }

    /// Parses the seven-segment legacy reference, ensuring unknown or corrupted materials are not silently downgraded.
    pub fn parse(reference: CredentialRef) -> Result<Self, CredentialReferenceError> {
        let parts = reference.as_str().split(':').collect::<Vec<_>>();
        if parts.len() != 7
            || parts[0] != "credential"
            || parts[1] != "kerminal"
            || parts[6] != REF_VERSION
        {
            return Err(CredentialReferenceError::InvalidFormat);
        }
        let kind = CredentialKind::parse(parts[2])?;
        let host_id =
            HostId::parse(parts[3]).map_err(|_| CredentialReferenceError::InvalidHostId)?;
        validate_component(host_id.as_str())?;
        let scope = CredentialScope::parse(parts[4])?;
        let material = CredentialMaterial::parse(parts[5])?;
        Ok(Self {
            reference,
            kind,
            host_id,
            scope,
            material,
        })
    }

    /// Returns the opaque vault key; its Debug implementation hides the full reference.
    pub fn reference(&self) -> &CredentialRef {
        &self.reference
    }

    /// Returns the protocol kind, for the vault entry and MCP receipts.
    pub fn kind(&self) -> &CredentialKind {
        &self.kind
    }

    /// Returns the stable host identity, for the application layer to check whether the reference matches the current host configuration.
    pub fn host_id(&self) -> &HostId {
        &self.host_id
    }

    /// Returns the target or jump-N scope.
    pub fn scope(&self) -> &CredentialScope {
        &self.scope
    }

    /// Returns the verified material type, deciding the Zeroizing wrapper type after decryption.
    pub const fn material(&self) -> CredentialMaterial {
        self.material
    }
}

impl fmt::Debug for CredentialReference {
    /// Host ID, scope, and opaque ref may all expose the user's connection layout, so only a fixed placeholder is output.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialReference([redacted])")
    }
}

impl fmt::Display for CredentialReferenceError {
    /// Outputs only static errors, not splicing input content into application logs or public errors.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidComponent => "credential reference component is invalid",
            Self::InvalidFormat => "credential reference format is invalid",
            Self::InvalidHostId => "credential host identity is invalid",
            Self::InvalidMaterial => "credential material is unsupported",
        })
    }
}

impl Error for CredentialReferenceError {}

/// Bounds reference component limits, preventing colons from changing field segmentation and restricting anomalous persisted input.
fn validate_component(value: &str) -> Result<(), CredentialReferenceError> {
    if value.is_empty()
        || value.chars().count() > MAX_COMPONENT_CHARS
        || value.contains(':')
        || value.chars().any(char::is_control)
    {
        return Err(CredentialReferenceError::InvalidComponent);
    }
    Ok(())
}
