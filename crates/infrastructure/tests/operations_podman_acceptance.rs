//! Isolate the real operations and end-to-end acceptance processes related to rootless Podman.
//!
//! Operates only on the private socket and primary container provided by `target/acceptance/linux/container-fixture.sh`;
//! the primary container, images, and private network are not created or removed here. Tests only create random directories under `/tmp` inside the container.
//! WSL entry point:
//! `cd /mnt/c/kong/personal-projects/Kerminal/代码/kerminal-gpui && bash target/acceptance/linux/container-fixture.sh run cargo +1.98.0 test --locked -p kerminal-infrastructure --test operations_podman_acceptance -- --ignored --nocapture`
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    connections::{ConnectionIntent, RemoteConnectionLease, RemoteConnectionService},
    files::{FileAccessProvider, FileService, MAX_TEXT_FILE_READ_BYTES},
    operations::{
        CommandExecutionLimits, CommandExecutionTarget, CommandInvocation, ContainerRuntimeService,
        OperationsCommandExecutor,
    },
    sessions::{PlainTextSnapshotRequest, SessionService},
};
use kerminal_domain::{
    files::{
        ContainerRuntime, DeleteTargetKind, FileEndpoint, RemotePath, WriteTextRequest,
        WriteTextStrategy,
    },
    identity::HostId,
    operations::{ContainerListQuery, ContainerTarget},
    sessions::{SessionOwner, TerminalSize},
};
use kerminal_infrastructure::{
    files::JsonFileBookmarkRepository,
    operations::{
        ContainerFileProvider, ContainerSessionTransportFactory,
        StructuredOperationsCommandExecutor,
    },
    sessions::{SessionManager, SessionRuntimeConfig},
};
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

const FIXTURE_NAME: &str = "kerminal-gpui-acceptance-20261016";
const FIXTURE_NETWORK: &str = "kerminal-gpui-acceptance-20261016";
const FIXTURE_IMAGE: &str = "docker.io/library/alpine:latest";
const FIXTURE_LABEL_KEY: &str = "kerminal.acceptance.fixture";
const FIXTURE_LABEL_VALUE: &str = "kerminal-container-fixture-20261016";
const PODMAN_CGROUP_V2_REQUIRED_MESSAGE: &str = "Podman 容器统计不可用：该环境需要 cgroup v2";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PodmanCgroupVersion {
    V1,
    V2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PodmanStatsCapability {
    stats_supported: bool,
    cgroup_v2_required: bool,
}

struct PodmanFixture {
    container_id: String,
    image: String,
    image_id: String,
    commands: Arc<StructuredOperationsCommandExecutor>,
    sessions: Arc<SessionManager>,
    containers: ContainerRuntimeService,
    files: FileService,
    _private_root: tempfile::TempDir,
}

impl PodmanFixture {
    /// Strictly verify the isolation environment of the fixture wrapper, and then assemble the local CLI target with the same session registry.
    ///
    /// Podman’s immutable image IDs are sometimes represented in plain hexadecimal format. It’s important to use a standardized notation to ensure that image comparisons are performed consistently, without relying on differences in CLI formatting.
    /// @author kongweiguang
    fn from_environment() -> Result<Self, Box<dyn Error>> {
        let engine = required_environment("KERM_ACCEPT_CONTAINER_ENGINE")?;
        let name = required_environment("KERM_ACCEPT_CONTAINER_NAME")?;
        let container_id = required_environment("KERM_ACCEPT_CONTAINER_ID")?;
        let image = required_environment("KERM_ACCEPT_CONTAINER_IMAGE")?;
        let image_id = required_environment("KERM_ACCEPT_CONTAINER_IMAGE_ID")?;
        let image_id = normalize_oci_image_id(&image_id)
            .ok_or_else(|| io_error("fixture image ID is not a valid SHA-256 digest"))?;
        let network = required_environment("KERM_ACCEPT_CONTAINER_NETWORK")?;
        let fixture_root =
            PathBuf::from(required_environment("KERM_ACCEPT_CONTAINER_FIXTURE_ROOT")?);
        let socket = required_environment("KERM_ACCEPT_CONTAINER_SOCKET")?;

        if engine != "podman"
            || name != FIXTURE_NAME
            || network != FIXTURE_NETWORK
            || image != FIXTURE_IMAGE
            || container_id.len() < 12
            || !container_id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || std::env::var("CONTAINER_HOST").ok().as_deref() != Some(socket.as_str())
            || std::env::var("DOCKER_HOST").ok().as_deref() != Some(socket.as_str())
        {
            return Err(
                io_error("Podman acceptance requires the task-private fixture wrapper").into(),
            );
        }
        for variable in [
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            let value = PathBuf::from(required_environment(variable)?);
            if !value.starts_with(&fixture_root) {
                return Err(io_error("Podman fixture XDG paths are not isolated").into());
            }
        }

        let remote: Arc<dyn RemoteConnectionService> = Arc::new(NoRemoteConnections);
        let commands = Arc::new(StructuredOperationsCommandExecutor::new(remote.clone()));
        let command_port: Arc<dyn OperationsCommandExecutor> = commands.clone();
        let session_factory = Arc::new(ContainerSessionTransportFactory::new(remote));
        let sessions = Arc::new(SessionManager::new(
            session_factory,
            Handle::current(),
            SessionRuntimeConfig::default(),
        ));
        let session_port: Arc<dyn SessionService> = sessions.clone();
        let containers = ContainerRuntimeService::new(command_port.clone(), session_port);
        let private_root = tempfile::tempdir()?;
        let provider: Arc<dyn FileAccessProvider> =
            Arc::new(ContainerFileProvider::new(command_port));
        let bookmarks = Arc::new(JsonFileBookmarkRepository::new(private_root.path()));
        let files = FileService::new(vec![provider], bookmarks)?;

        Ok(Self {
            container_id,
            image,
            image_id,
            commands,
            sessions,
            containers,
            files,
            _private_root: private_root,
        })
    }

    /// Construct the local Podman endpoint; the container ID is always derived from the read-only metadata stored in the isolated fixture.
    fn target(&self) -> ContainerTarget {
        ContainerTarget {
            host_id: None,
            runtime: ContainerRuntime::Podman,
            container_id: self.container_id.clone(),
        }
    }

    /// When creating container-based endpoint files, they are all standardized according to the container path normalization rules.
    fn file_endpoint(&self, path: &str) -> Result<FileEndpoint, Box<dyn Error>> {
        Ok(FileEndpoint::Container {
            host_id: None,
            runtime: ContainerRuntime::Podman,
            container_id: self.container_id.clone(),
            path: RemotePath::parse_container(path)
                .map_err(|_| io_error("container acceptance path is invalid"))?,
        })
    }
}

/// This fixture only accesses the local Podman service. Any attempts to use the SSH path will result in immediate errors. No connections are established, and the known_hosts file is not updated either.
struct NoRemoteConnections;

#[async_trait]
impl RemoteConnectionService for NoRemoteConnections {
    /// This acceptance criterion does not allow the container’s CLI to establish connections to SSH-enabled hosts.
    async fn connect(
        &self,
        _host_id: HostId,
        _intent: ConnectionIntent,
        _cancel: CancellationToken,
    ) -> AppResult<RemoteConnectionLease> {
        Err(AppError::unsupported("Podman acceptance disables SSH"))
    }
}

/// Verify the statistical capabilities of the real Podman, and continue the complete file and session process under the constraints of the identified cgroup v1.
///
/// The cgroup version is retrieved from the `podman info` of the isolated socket. Only those
/// security error messages that match exactly are allowed to be processed by version 1. If cleanup
/// fails, only a fixed stage name will be reported, to avoid recording any information related to
/// host command diagnostics in the acceptance logs.
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the task-private rootless Podman fixture; see this file's environment contract"]
async fn operations_container_and_file_protocol_round_trip() -> Result<(), Box<dyn Error>> {
    let fixture = PodmanFixture::from_environment()?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let scratch = format!(
        "/tmp/kerminal-gpui-acceptance-{}-{nonce}",
        std::process::id()
    );
    let scratch_endpoint = fixture.file_endpoint(&scratch)?;
    let text_endpoint = fixture.file_endpoint(&format!("{scratch}/sub/config 'quoted'.txt"))?;

    let exercise = exercise_podman_operations(&fixture, &text_endpoint).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let sessions_cleanup = fixture
        .sessions
        .close_all_until(deadline)
        .await
        .map_err(|_| io_error("Podman acceptance stage: session cleanup"));
    let files_cleanup = fixture
        .files
        .delete(
            CancellationToken::new(),
            scratch_endpoint.clone(),
            DeleteTargetKind::Directory,
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: scratch cleanup"));
    let scratch_readback = fixture
        .files
        .list_directory(CancellationToken::new(), scratch_endpoint)
        .await;
    let container_readback = fixture
        .containers
        .inspect(fixture.target(), CancellationToken::new())
        .await
        .map_err(|_| io_error("Podman acceptance stage: final container inspect"));
    fixture.commands.begin_shutdown(deadline);
    let commands_cleanup = fixture
        .commands
        .shutdown_until(deadline)
        .await
        .map_err(|_| io_error("Podman acceptance stage: command executor cleanup"));

    let stats_capability = exercise?;
    println!(
        "Podman acceptance: statsSupported={}, cgroupV2Required={}",
        stats_capability.stats_supported, stats_capability.cgroup_v2_required
    );
    sessions_cleanup?;
    files_cleanup?;
    match scratch_readback {
        Err(error) if error.public_code() == kerminal_application::PublicErrorCode::NotFound => {}
        Ok(_) => return Err(io_error("Podman scratch directory remained after cleanup").into()),
        Err(error) => return Err(error.into()),
    }
    let container = container_readback?;
    if !container.running || !container.id.eq_ignore_ascii_case(&fixture.container_id) {
        return Err(io_error("fixture container changed during operations acceptance").into());
    }
    commands_cleanup?;
    Ok(())
}

/// Actually calling the container/file/session services; statistics can be skipped only under precise restricted error conditions within cgroup v1.
///
/// If other stats fail, the overall acceptance must also fail. However, real logs, interactive
/// executions, and file operations can continue as planned within the known limitations. When
/// classification fails, only information about local enumeration, stable error codes, and whether
/// fixed messages match the actual situation should be displayed. This helps prevent the inclusion
/// of remote stderr messages in the logs.
/// @author kongweiguang
async fn exercise_podman_operations(
    fixture: &PodmanFixture,
    text_endpoint: &FileEndpoint,
) -> Result<PodmanStatsCapability, Box<dyn Error>> {
    verify_fixture_image(fixture)
        .await
        .map_err(|_| io_error("Podman acceptance stage: fixture image verification"))?;
    let target = fixture.target();
    let listed = fixture
        .containers
        .list(
            ContainerListQuery {
                host_id: None,
                runtime: ContainerRuntime::Podman,
                include_stopped: true,
            },
            CancellationToken::new(),
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container list"))?;
    if !listed.iter().any(|entry| {
        entry
            .target
            .container_id
            .eq_ignore_ascii_case(&fixture.container_id)
            && entry.name.trim_start_matches('/') == FIXTURE_NAME
            && entry
                .labels
                .iter()
                .any(|(key, value)| key == FIXTURE_LABEL_KEY && value == FIXTURE_LABEL_VALUE)
    }) {
        return Err(io_error("isolated fixture container was absent from Podman list").into());
    }

    let inspect = fixture
        .containers
        .inspect(target.clone(), CancellationToken::new())
        .await
        .map_err(|_| io_error("Podman acceptance stage: container inspect"))?;
    if !inspect.running
        || !inspect.id.eq_ignore_ascii_case(&fixture.container_id)
        || inspect.image != fixture.image
    {
        return Err(io_error("Podman inspect did not identify the running fixture").into());
    }
    let cgroup_version = read_podman_cgroup_version(fixture)
        .await
        .map_err(|_| io_error("Podman acceptance stage: cgroup metadata"))?;
    let stats_capability = match fixture
        .containers
        .stats(target.clone(), CancellationToken::new())
        .await
    {
        Ok(stats) => {
            if stats.raw.trim().is_empty() {
                return Err(io_error("Podman stats returned no runtime snapshot").into());
            }
            PodmanStatsCapability {
                stats_supported: true,
                cgroup_v2_required: false,
            }
        }
        Err(error)
            if cgroup_version == PodmanCgroupVersion::V1
                && error.public_code() == PublicErrorCode::RemoteExit
                && error.public_message() == PODMAN_CGROUP_V2_REQUIRED_MESSAGE =>
        {
            PodmanStatsCapability {
                stats_supported: false,
                cgroup_v2_required: true,
            }
        }
        Err(error) => {
            let cgroup_version = match cgroup_version {
                PodmanCgroupVersion::V1 => "v1",
                PodmanCgroupVersion::V2 => "v2",
            };
            let expected_message = error.public_message() == PODMAN_CGROUP_V2_REQUIRED_MESSAGE;
            return Err(io_error(&format!(
                "Podman acceptance stage: container stats (cgroupVersion={cgroup_version}, publicCode={}, expectedCgroupV2Message={expected_message})",
                error.public_code().as_str(),
            ))
            .into());
        }
    };
    let logs = fixture
        .containers
        .logs(target.clone(), 20, CancellationToken::new())
        .await
        .map_err(|_| io_error("Podman acceptance stage: container logs"))?;
    if logs.target != target || logs.truncated {
        return Err(io_error("Podman tail logs returned a mismatched or truncated result").into());
    }

    let marker = format!("KERMINAL_PODMAN_EXEC_{}", std::process::id());
    let session = fixture
        .containers
        .open_exec(
            target,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                format!("printf '%s\\n' '{marker}'; sleep 20"),
            ],
            SessionOwner::Service {
                name: "operations-podman-acceptance".to_owned(),
            },
            TerminalSize::default(),
            CancellationToken::new(),
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container exec session open"))?;
    wait_for_session_marker(fixture.sessions.as_ref(), &session.session_id, &marker)
        .await
        .map_err(|_| io_error("Podman acceptance stage: container exec output"))?;
    fixture
        .sessions
        .close_until(session.session_id, Instant::now() + Duration::from_secs(12))
        .await
        .map_err(|_| io_error("Podman acceptance stage: container exec session close"))?;

    let directory = match text_endpoint {
        FileEndpoint::Container { path, .. } => path.parent(),
        _ => None,
    }
    .ok_or_else(|| io_error("scratch file endpoint has no directory"))?;
    let directory_endpoint = FileEndpoint::Container {
        host_id: None,
        runtime: ContainerRuntime::Podman,
        container_id: fixture.container_id.clone(),
        path: directory.clone(),
    };
    fixture
        .files
        .create_directory(CancellationToken::new(), directory_endpoint.clone())
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file create directory"))?;

    let original = "container acceptance: first revision\n";
    fixture
        .files
        .write_text_file(
            CancellationToken::new(),
            WriteTextRequest {
                endpoint: text_endpoint.clone(),
                content: original.to_owned(),
                strategy: WriteTextStrategy::CreateNew,
            },
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file create"))?;
    let opened = fixture
        .files
        .read_text_file(
            CancellationToken::new(),
            text_endpoint.clone(),
            MAX_TEXT_FILE_READ_BYTES,
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file read"))?;
    if opened.content != original || opened.truncated {
        return Err(io_error("container text read did not return the created content").into());
    }

    let updated = "container acceptance: compare-and-swap revision\n";
    fixture
        .files
        .write_text_file(
            CancellationToken::new(),
            WriteTextRequest {
                endpoint: text_endpoint.clone(),
                content: updated.to_owned(),
                strategy: WriteTextStrategy::CompareRevision(opened.revision),
            },
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file compare-and-swap write"))?;
    let preview = fixture
        .files
        .preview_file(CancellationToken::new(), text_endpoint.clone(), 256)
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file preview"))?;
    if preview.binary || preview.truncated || preview.bytes != updated.as_bytes() {
        return Err(io_error("container preview did not preserve the updated text bytes").into());
    }

    let listing = fixture
        .files
        .list_directory(CancellationToken::new(), directory_endpoint.clone())
        .await
        .map_err(|_| io_error("Podman acceptance stage: container directory list"))?;
    let expected_name = "config 'quoted'.txt";
    let entry = listing
        .entries
        .iter()
        .find(|entry| entry.name == expected_name)
        .ok_or_else(|| io_error("BusyBox-compatible directory listing missed a quoted filename"))?;
    if entry.raw.is_some() {
        return Err(io_error("container listing fabricated protocol raw metadata").into());
    }

    fixture
        .files
        .chmod(CancellationToken::new(), text_endpoint.clone(), 0o600)
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file chmod"))?;
    let renamed = fixture.file_endpoint(&format!("{directory}/renamed config.txt"))?;
    fixture
        .files
        .rename(
            CancellationToken::new(),
            text_endpoint.clone(),
            renamed.clone(),
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file rename"))?;
    let renamed_document = fixture
        .files
        .read_text_file(
            CancellationToken::new(),
            renamed.clone(),
            MAX_TEXT_FILE_READ_BYTES,
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: renamed container file read"))?;
    if renamed_document.content != updated {
        return Err(io_error("container rename did not preserve file content").into());
    }
    fixture
        .files
        .delete(CancellationToken::new(), renamed, DeleteTargetKind::File)
        .await
        .map_err(|_| io_error("Podman acceptance stage: container file delete"))?;
    fixture
        .files
        .delete(
            CancellationToken::new(),
            directory_endpoint,
            DeleteTargetKind::Directory,
        )
        .await
        .map_err(|_| io_error("Podman acceptance stage: container directory delete"))?;
    Ok(stats_capability)
}

/// Reading the cgroup version from the Podman socket pointed to by the fixture wrapper. Unknown formats must be rejected rather than guessed.
///
/// Only the `host.cgroupVersion` field is parsed, to avoid including information about other hosts in the acceptance output.
/// @author kongweiguang
async fn read_podman_cgroup_version(
    fixture: &PodmanFixture,
) -> Result<PodmanCgroupVersion, Box<dyn Error>> {
    let output = fixture
        .commands
        .execute(
            CommandExecutionTarget::Local,
            CommandInvocation::new(
                "podman",
                vec!["info".to_owned(), "--format".to_owned(), "json".to_owned()],
            ),
            CommandExecutionLimits {
                timeout: Duration::from_secs(10),
                max_output_bytes: 1024 * 1024,
            },
            CancellationToken::new(),
        )
        .await?;
    if output.exit_code != Some(0) || output.truncated {
        return Err(io_error("Podman info did not return complete cgroup metadata").into());
    }
    let document: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| io_error("Podman info JSON could not be parsed"))?;
    match document
        .get("host")
        .and_then(|host| host.get("cgroupVersion"))
        .and_then(serde_json::Value::as_str)
    {
        Some("v1") => Ok(PodmanCgroupVersion::V1),
        Some("v2") => Ok(PodmanCgroupVersion::V2),
        _ => Err(io_error("Podman info has an unknown cgroup version").into()),
    }
}

/// By reading-back the immutable image ID using a fixed tag during actual runtime, the normalized format still matches exactly with the fixture values.
/// @author kongweiguang
async fn verify_fixture_image(fixture: &PodmanFixture) -> Result<(), Box<dyn Error>> {
    let result = fixture
        .commands
        .execute(
            CommandExecutionTarget::Local,
            CommandInvocation::new(
                "podman",
                vec![
                    "image".to_owned(),
                    "inspect".to_owned(),
                    "--format".to_owned(),
                    "{{.Id}}".to_owned(),
                    fixture.image.clone(),
                ],
            ),
            CommandExecutionLimits {
                timeout: Duration::from_secs(10),
                max_output_bytes: 4096,
            },
            CancellationToken::new(),
        )
        .await?;
    let image_id = std::str::from_utf8(&result.stdout)?.trim();
    let image_id = normalize_oci_image_id(image_id);
    if result.exit_code != Some(0)
        || image_id.as_deref() != Some(fixture.image_id.as_str())
        || result.truncated
    {
        return Err(
            io_error("fixture image reference did not resolve to its pinned image ID").into(),
        );
    }
    Ok(())
}

/// The bounded polling terminal engine snapshot confirms that the marker comes from the actual Podman exec PTY output.
async fn wait_for_session_marker(
    sessions: &dyn SessionService,
    session_id: &kerminal_domain::identity::SessionId,
    marker: &str,
) -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let snapshot = sessions
                .plaintext_snapshot(
                    session_id.clone(),
                    PlainTextSnapshotRequest {
                        include_scrollback: true,
                        max_lines: 128,
                        max_bytes: Some(16 * 1024),
                    },
                )
                .await?;
            if snapshot.text.contains(marker) {
                return Ok::<(), kerminal_application::AppError>(());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .map_err(|_| io_error("Podman exec terminal marker timed out"))??;
    Ok(())
}

/// Reading a non-empty variable from the fixture wrapper. Error messages only contain the field names, without any information about the socket or environment data.
fn required_environment(name: &str) -> Result<String, Box<dyn Error>> {
    let value =
        std::env::var(name).map_err(|_| io_error(&format!("missing fixture field {name}")))?;
    if value.trim().is_empty() {
        return Err(io_error("Podman fixture metadata contains an empty value").into());
    }
    Ok(value)
}

/// The reasons for failure in the acceptance process are now presented as simple errors, without any detailed information about credentials. This makes it easier for engineers to locate the issues in the remote logs.
fn io_error(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.to_owned())
}

/// Convert the bare SHA-256 IDs of Podman, or those with prefixes, into unique lowercase forms. Identity values that are incomplete or derived using other algorithms still cannot be accepted.
/// @author kongweiguang
fn normalize_oci_image_id(value: &str) -> Option<String> {
    let digest = match value.strip_prefix("sha256:") {
        Some(digest) => digest,
        None if value.len() == 64 => value,
        None => return None,
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("sha256:{}", digest.to_ascii_lowercase()))
}

/// It defines the equivalence relationships between different CLI output formats. At the same time, it ensures that any malformed digests are rejected at the fixture boundary.
/// @author kongweiguang
#[test]
fn normalizes_only_valid_sha256_image_ids() {
    let digest = "0123456789abcdef".repeat(4);
    let uppercase_digest = digest.to_ascii_uppercase();
    let expected = format!("sha256:{digest}");
    let cases = [
        ("bare lowercase", digest.clone(), Some(expected.clone())),
        (
            "prefixed lowercase",
            format!("sha256:{digest}"),
            Some(expected.clone()),
        ),
        (
            "bare uppercase",
            uppercase_digest.clone(),
            Some(expected.clone()),
        ),
        (
            "prefixed uppercase digest",
            format!("sha256:{uppercase_digest}"),
            Some(expected),
        ),
        ("short digest", digest[..63].to_owned(), None),
        ("long digest", format!("{digest}0"), None),
        ("non-hex digest", format!("{}g", &digest[..63]), None),
        ("wrong algorithm", format!("sha512:{digest}"), None),
    ];

    for (case, input, expected) in cases {
        assert_eq!(normalize_oci_image_id(&input), expected, "case: {case}");
    }
}
