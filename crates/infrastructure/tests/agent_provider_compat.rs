//! The agent is currently testing the boundaries of the session, the metadata of the provider, and the fail-closed contract.
//!
//! @author kongweiguang

use std::{fs, path::PathBuf};

use kerminal_application::agents::{
    AgentProviderSessionStatus, AgentWorkspaceDocument, AgentWorkspaceDocumentContent,
    AgentWorkspaceDocumentKind, AgentWorkspaceRepository, AgentWorkspaceRevision,
};
use kerminal_domain::{
    agents::{
        AgentProvider, AgentProviderSession, AgentSession, AgentSessionLaunch, AgentSessionScope,
    },
    identity::AgentSessionId,
};
use kerminal_infrastructure::agents::FileAgentWorkspaceRepository;
use tokio_util::sync::CancellationToken;

const LEGACY_SESSION: &str =
    include_str!("../../../tests/fixtures/agents/agent_session_v0_3_45.toml");
const LEGACY_PROVIDER: &str =
    include_str!("../../../tests/fixtures/agents/provider_session_v0_3_45.toml");
const SESSION_ID: &str = "ags-fixture";

struct IsolatedRoot {
    root: PathBuf,
    _directory: tempfile::TempDir,
}

impl IsolatedRoot {
    /// Each contract use case uses a separate temporary data root, without accessing the user configuration directory.
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("create isolated data root");
        Self {
            root: directory.path().to_path_buf(),
            _directory: directory,
        }
    }

    /// Move the frozen versions of fixtures to the actual session/provider path, so that they can be read by the adapter.
    fn seed_legacy_session(&self, session: &str, provider: Option<&str>) {
        let session_root = self.root.join("agents").join("sessions").join(SESSION_ID);
        fs::create_dir_all(&session_root).expect("create synthetic session directory");
        fs::write(session_root.join("session.toml"), session).expect("write legacy session");
        if let Some(provider) = provider {
            fs::write(session_root.join("provider.toml"), provider)
                .expect("write legacy provider metadata");
        }
    }

    /// Returns a fixed compatible path, which helps ensure that the original bytes are not overwritten in case of an assertion failure.
    fn session_file(&self, name: &str) -> PathBuf {
        self.root
            .join("agents")
            .join("sessions")
            .join(SESSION_ID)
            .join(name)
    }
}

/// Use the current storage writer to establish a valid session, afin to avoid interruptions caused by old-style sessions during testing.
///
/// @author kongweiguang
async fn seed_current_session(root: &IsolatedRoot) {
    let repository = FileAgentWorkspaceRepository::new(root.root.clone());
    repository
        .create_session_root(session_id(), CancellationToken::new())
        .await
        .expect("create current session directory");
    repository
        .write_documents(
            session_id(),
            vec![AgentWorkspaceDocument {
                kind: AgentWorkspaceDocumentKind::Session,
                content: AgentWorkspaceDocumentContent::Session(Box::new(new_session())),
                expected_revision: AgentWorkspaceRevision::Missing,
            }],
            CancellationToken::new(),
        )
        .await
        .expect("write current session through repository");
}

/// Convert the synthetic baseline ID into an opaque identifier that can be used by the application’s port.
fn session_id() -> AgentSessionId {
    AgentSessionId::parse(SESSION_ID).expect("valid synthetic session id")
}

/// Create a schema with no private content related to the provider, intended for handling failed write attempts.
fn replacement_provider() -> AgentProviderSession {
    AgentProviderSession {
        schema_version: 1,
        provider: AgentProvider::Codex,
        provider_session_id: Some("replacement-session-fixture".to_owned()),
        resume_command: Some("codex resume --last".to_owned()),
        resume_supported: true,
        last_resume_at: None,
    }
}

/// Write a complete scope for the current format, to avoid persisting the transient default state during testing.
///
/// @author kongweiguang
fn new_session() -> AgentSession {
    AgentSession::new(
        session_id(),
        AgentProvider::Codex,
        None,
        "Provider compatibility session".to_owned(),
        "2026-10-17T00:00:00Z".to_owned(),
        "C:/test/kerminal".to_owned(),
        "C:/test/kerminal/agents/ags-fixture".to_owned(),
        AgentSessionLaunch {
            command_label: "Codex".to_owned(),
            shell: "codex".to_owned(),
            args: Vec::new(),
            cwd: "C:/test/kerminal/agents/ags-fixture".to_owned(),
        },
        Some(AgentSessionScope::Global),
        None,
    )
    .expect("test session satisfies the domain invariants")
}

#[tokio::test]
/// Regular readers refuse to use old sessions, and do not overwrite the original data. The provider’s reading operations need to be verified independently after the migration process is completed.
///
/// @author kongweiguang
async fn ordinary_reader_rejects_legacy_session_without_rewriting_it() {
    let root = IsolatedRoot::new();
    root.seed_legacy_session(LEGACY_SESSION, Some(LEGACY_PROVIDER));
    let repository = FileAgentWorkspaceRepository::new(root.root.clone());

    let original_session = fs::read(root.session_file("session.toml")).unwrap();
    let error = repository
        .read_session(session_id(), CancellationToken::new())
        .await
        .expect_err("legacy session data must be migrated before current reads");
    assert_eq!(
        error.public_code(),
        kerminal_application::PublicErrorCode::ConfigurationCorrupt
    );
    assert_eq!(
        fs::read(root.session_file("session.toml")).unwrap(),
        original_session,
        "ordinary reads must not rewrite migration input"
    );
}

#[tokio::test]
/// When the new session and provider are written in the same batch they share one journal, and the provider and session identities must match.
///
/// @author kongweiguang
async fn writes_session_and_provider_as_one_valid_pair() {
    let root = IsolatedRoot::new();
    let repository = FileAgentWorkspaceRepository::new(root.root.clone());
    repository
        .create_session_root(session_id(), CancellationToken::new())
        .await
        .expect("create isolated session directory");
    let provider: AgentProviderSession = toml::from_str(LEGACY_PROVIDER).unwrap();
    let session = new_session();

    repository
        .write_documents(
            session_id(),
            vec![
                AgentWorkspaceDocument {
                    kind: AgentWorkspaceDocumentKind::Session,
                    content: AgentWorkspaceDocumentContent::Session(Box::new(session.clone())),
                    expected_revision: AgentWorkspaceRevision::Missing,
                },
                AgentWorkspaceDocument {
                    kind: AgentWorkspaceDocumentKind::Provider,
                    content: AgentWorkspaceDocumentContent::Provider(provider.clone()),
                    expected_revision: AgentWorkspaceRevision::Missing,
                },
            ],
            CancellationToken::new(),
        )
        .await
        .expect("commit new session and provider in one journal transaction");
    assert!(root.session_file("session.toml").is_file());
    assert!(root.session_file("provider.toml").is_file());
    let provider_snapshot = repository
        .read_provider_session(session_id(), CancellationToken::new())
        .await
        .expect("read the committed provider document");
    let AgentProviderSessionStatus::Available(mut provider_value) = provider_snapshot.status else {
        panic!("committed provider metadata must be available");
    };
    assert_eq!(
        provider_value.provider_session_id.as_deref(),
        Some("provider-session-fixture")
    );
    assert_eq!(
        provider_value.resume_command.as_deref(),
        Some("codex resume --last")
    );
    let debug = format!("{provider_value:?}");
    assert!(!debug.contains("provider-session-fixture"));
    assert!(!debug.contains("codex resume --last"));
    provider_value.last_resume_at = Some("1720000010".to_owned());
    repository
        .write_provider_session(
            session_id(),
            provider_value,
            provider_snapshot.revision,
            CancellationToken::new(),
        )
        .await
        .expect("update current provider metadata through the shared journal");
    let rewritten_provider = fs::read_to_string(root.session_file("provider.toml")).unwrap();
    assert!(rewritten_provider.contains("provider_session_id = \"provider-session-fixture\""));
    assert!(rewritten_provider.contains("resume_command = \"codex resume --last\""));
    assert!(rewritten_provider.contains("last_resume_at = \"1720000010\""));

    let mismatch_root = IsolatedRoot::new();
    let mismatch_repository = FileAgentWorkspaceRepository::new(mismatch_root.root.clone());
    mismatch_repository
        .create_session_root(session_id(), CancellationToken::new())
        .await
        .expect("create second isolated session directory");
    let mut mismatched_provider = provider;
    mismatched_provider.provider = AgentProvider::Claude;
    assert!(
        mismatch_repository
            .write_documents(
                session_id(),
                vec![
                    AgentWorkspaceDocument {
                        kind: AgentWorkspaceDocumentKind::Session,
                        content: AgentWorkspaceDocumentContent::Session(Box::new(new_session())),
                        expected_revision: AgentWorkspaceRevision::Missing,
                    },
                    AgentWorkspaceDocument {
                        kind: AgentWorkspaceDocumentKind::Provider,
                        content: AgentWorkspaceDocumentContent::Provider(mismatched_provider),
                        expected_revision: AgentWorkspaceRevision::Missing,
                    },
                ],
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert!(!mismatch_root.session_file("session.toml").exists());
    assert!(!mismatch_root.session_file("provider.toml").exists());
}

#[tokio::test]
/// Both the future schema and the corrupted provider are accessible. Normal CAS writes are rejected, and the original bytes are retained for explicit recovery purposes.
///
/// @author kongweiguang
async fn future_or_malformed_provider_is_never_replaced_by_normal_write() {
    let cases = [
        (
            "schema_version = 99\nprovider = \"codex\"\nresume_supported = true\n",
            AgentProviderSessionStatus::UnsupportedSchemaVersion(99),
        ),
        (
            "schema_version = 99\nprovider = \"codex\"\nresume_supported = true\nnew_resume_field = \"preserve-me\"\n",
            AgentProviderSessionStatus::UnsupportedSchemaVersion(99),
        ),
        (
            "schema_version = 1\nprovider = \"codex\"\nresume_supported = nope\n",
            AgentProviderSessionStatus::Malformed,
        ),
        (
            "schema_version = 1\nprovider = \"claude\"\nresume_supported = true\n",
            AgentProviderSessionStatus::ProviderMismatch,
        ),
    ];
    for (contents, expected_status) in cases {
        let root = IsolatedRoot::new();
        seed_current_session(&root).await;
        fs::write(root.session_file("provider.toml"), contents)
            .expect("write synthetic malformed provider document");
        let repository = FileAgentWorkspaceRepository::new(root.root.clone());
        let snapshot = repository
            .read_provider_session(session_id(), CancellationToken::new())
            .await
            .expect("classify provider file");
        assert_eq!(snapshot.status, expected_status);
        let original = fs::read(root.session_file("provider.toml")).unwrap();

        assert!(
            repository
                .write_provider_session(
                    session_id(),
                    replacement_provider(),
                    snapshot.revision,
                    CancellationToken::new(),
                )
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(root.session_file("provider.toml")).unwrap(),
            original
        );
    }
}

#[tokio::test]
/// When there is a valid session, but the provider file is missing, “Missing” and independent CAS baseline values will be returned.
///
/// @author kongweiguang
async fn missing_provider_is_not_confused_with_corrupt_provider() {
    let root = IsolatedRoot::new();
    seed_current_session(&root).await;
    let repository = FileAgentWorkspaceRepository::new(root.root.clone());

    let snapshot = repository
        .read_provider_session(session_id(), CancellationToken::new())
        .await
        .expect("read absent provider metadata");
    assert_eq!(snapshot.status, AgentProviderSessionStatus::Missing);
    assert_eq!(snapshot.revision, AgentWorkspaceRevision::Missing);
    assert!(snapshot.path.ends_with("provider.toml"));
}

#[tokio::test]
/// The bad or future sessions cannot be overwritten using known revisions. This prevents any generic documents from being written, thereby preventing the deletion of recovery evidence.
///
/// @author kongweiguang
async fn future_session_schema_is_preserved_on_write_attempt() {
    let root = IsolatedRoot::new();
    let future_session = LEGACY_SESSION.replacen("schema_version = 1", "schema_version = 23", 1);
    root.seed_legacy_session(&future_session, Some(LEGACY_PROVIDER));
    let repository = FileAgentWorkspaceRepository::new(root.root.clone());
    let raw = repository
        .read_document(
            session_id(),
            AgentWorkspaceDocumentKind::Session,
            CancellationToken::new(),
        )
        .await
        .expect("raw revision remains available for diagnostics");
    let original = fs::read(root.session_file("session.toml")).unwrap();

    assert!(
        repository
            .write_documents(
                session_id(),
                vec![AgentWorkspaceDocument {
                    kind: AgentWorkspaceDocumentKind::Session,
                    content: AgentWorkspaceDocumentContent::Session(Box::new(new_session())),
                    expected_revision: raw.revision,
                }],
                CancellationToken::new(),
            )
            .await
            .is_err()
    );
    assert_eq!(
        fs::read(root.session_file("session.toml")).unwrap(),
        original
    );
}
