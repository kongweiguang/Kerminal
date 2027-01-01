//! Acceptance of dual-remote SFTP transfer and two-hop connections, without mistaking the same-host fixture for a same-endpoint optimization.
//!
//! @author kongweiguang

use std::fs;

use kerminal_core::model::files::{
    ConflictPolicy, FileEndpoint, TransferKind, TransferStatus, WriteTextRequest, WriteTextStrategy,
};
use tokio_util::sync::CancellationToken;

use super::{
    AcceptanceResult, SftpAcceptanceFixture, remote_child, request, require, run_transfer,
};

/// Copies files and directories in both directions between distinct HostIds and independent random directories, reading back from both ends to verify the source is intact.
///
/// @author kongweiguang
pub(super) async fn exercise_remote_to_remote(fixture: &SftpAcceptanceFixture) -> AcceptanceResult {
    require(
        fixture.host_id != fixture.source_host_id,
        "dual-remote fixture reused one host identity",
    )?;

    let local_source = fixture.local_root.path().join("remote-copy-source.bin");
    let bytes = (0..96 * 1024)
        .map(|index| ((index * 47 + index / 113) % 256) as u8)
        .collect::<Vec<_>>();
    fs::write(&local_source, &bytes)?;
    let remote_source = remote_child(
        &fixture.source_host_id,
        &fixture.source_workspace,
        "source-文件.bin",
    )?;
    let uploaded = run_transfer(
        fixture,
        "remote_to_remote.upload_source_file",
        request(
            FileEndpoint::Local { path: local_source },
            remote_source.clone(),
            TransferKind::File,
            ConflictPolicy::Overwrite,
        ),
    )
    .await?;
    require(
        uploaded.status == TransferStatus::Succeeded,
        "dual-remote test source upload did not complete",
    )?;

    let remote_destination =
        remote_child(&fixture.host_id, &fixture.workspace, "destination-文件.bin")?;
    let source_host = remote_source
        .host_id()
        .ok_or_else(|| std::io::Error::other("dual-remote source lost its host identity"))?;
    let destination_host = remote_destination
        .host_id()
        .ok_or_else(|| std::io::Error::other("dual-remote destination lost its host identity"))?;
    require(
        source_host != destination_host,
        "cross-host transfer accidentally used one remote endpoint",
    )?;
    let copied = run_transfer(
        fixture,
        "remote_to_remote.copy_file",
        request(
            remote_source.clone(),
            remote_destination.clone(),
            TransferKind::File,
            ConflictPolicy::Overwrite,
        ),
    )
    .await?;
    require(
        copied.status == TransferStatus::Succeeded
            && copied.commit_summary.committed_entries() == 1,
        "remote-to-remote file transfer did not confirm its destination",
    )?;
    for endpoint in [&remote_source, &remote_destination] {
        let preview = fixture
            .files
            .preview_file(CancellationToken::new(), endpoint.clone(), bytes.len())
            .await?;
        require(
            preview.bytes == bytes,
            "remote-to-remote file content differs at one endpoint",
        )?;
    }

    let reverse_file = remote_child(
        &fixture.source_host_id,
        &fixture.source_workspace,
        "reverse-文件.bin",
    )?;
    let reverse_copied = run_transfer(
        fixture,
        "remote_to_remote.copy_file_reverse",
        request(
            remote_destination.clone(),
            reverse_file.clone(),
            TransferKind::File,
            ConflictPolicy::Overwrite,
        ),
    )
    .await?;
    require(
        reverse_copied.status == TransferStatus::Succeeded
            && reverse_copied.commit_summary.committed_entries() == 1,
        "reverse remote file transfer did not confirm its destination",
    )?;
    for endpoint in [&remote_destination, &reverse_file] {
        let preview = fixture
            .files
            .preview_file(CancellationToken::new(), endpoint.clone(), bytes.len())
            .await?;
        require(
            preview.bytes == bytes,
            "reverse remote file content differs at one endpoint",
        )?;
    }

    let source_tree = remote_child(
        &fixture.source_host_id,
        &fixture.source_workspace,
        "source-tree",
    )?;
    fixture
        .files
        .create_directory(CancellationToken::new(), source_tree.clone())
        .await?;
    let source_tree_path = endpoint_path(&source_tree)?;
    let source_nested = remote_child(&fixture.source_host_id, &source_tree_path, "nested")?;
    fixture
        .files
        .create_directory(CancellationToken::new(), source_nested.clone())
        .await?;
    write_remote_text(
        fixture,
        &fixture.source_host_id,
        &source_tree_path,
        "replace.txt",
        "from second remote",
    )
    .await?;
    write_remote_text(
        fixture,
        &fixture.source_host_id,
        &endpoint_path(&source_nested)?,
        "nested.txt",
        "nested from second remote",
    )
    .await?;

    let destination_tree = remote_child(&fixture.host_id, &fixture.workspace, "destination-tree")?;
    fixture
        .files
        .create_directory(CancellationToken::new(), destination_tree.clone())
        .await?;
    let destination_tree_path = endpoint_path(&destination_tree)?;
    write_remote_text(
        fixture,
        &fixture.host_id,
        &destination_tree_path,
        "preserve.txt",
        "target-only",
    )
    .await?;
    write_remote_text(
        fixture,
        &fixture.host_id,
        &destination_tree_path,
        "replace.txt",
        "old target value",
    )
    .await?;

    let merged = run_transfer(
        fixture,
        "remote_to_remote.merge_directory",
        request(
            source_tree,
            destination_tree.clone(),
            TransferKind::Directory,
            ConflictPolicy::Overwrite,
        ),
    )
    .await?;
    require(
        merged.status == TransferStatus::Succeeded
            && merged.commit_summary.committed_entries() >= 2,
        "remote-to-remote directory merge did not confirm copied entries",
    )?;
    let top = fixture
        .files
        .list_directory(CancellationToken::new(), destination_tree.clone())
        .await?;
    require(
        top.entries.iter().any(|entry| entry.name == "preserve.txt"),
        "remote-to-remote merge removed a destination-only file",
    )?;
    require(
        read_remote_text(
            fixture,
            &fixture.host_id,
            &destination_tree_path,
            "replace.txt",
        )
        .await?
            == "from second remote",
        "remote-to-remote merge did not replace the matching file",
    )?;
    let copied_nested = remote_child(&fixture.host_id, &destination_tree_path, "nested")?;
    require(
        read_remote_text(
            fixture,
            &fixture.host_id,
            &endpoint_path(&copied_nested)?,
            "nested.txt",
        )
        .await?
            == "nested from second remote",
        "remote-to-remote directory transfer lost a nested file",
    )?;
    require(
        read_remote_text(
            fixture,
            &fixture.source_host_id,
            &source_tree_path,
            "replace.txt",
        )
        .await?
            == "from second remote"
            && read_remote_text(
                fixture,
                &fixture.source_host_id,
                &endpoint_path(&source_nested)?,
                "nested.txt",
            )
            .await?
                == "nested from second remote",
        "remote-to-remote directory source changed after transfer",
    )?;

    let reverse_tree = remote_child(
        &fixture.source_host_id,
        &fixture.source_workspace,
        "reverse-tree",
    )?;
    fixture
        .files
        .create_directory(CancellationToken::new(), reverse_tree.clone())
        .await?;
    let reverse_tree_path = endpoint_path(&reverse_tree)?;
    write_remote_text(
        fixture,
        &fixture.source_host_id,
        &reverse_tree_path,
        "source-only.txt",
        "preserve destination-only content",
    )
    .await?;
    write_remote_text(
        fixture,
        &fixture.source_host_id,
        &reverse_tree_path,
        "replace.txt",
        "old reverse target value",
    )
    .await?;

    let reverse_merged = run_transfer(
        fixture,
        "remote_to_remote.merge_directory_reverse",
        request(
            destination_tree.clone(),
            reverse_tree.clone(),
            TransferKind::Directory,
            ConflictPolicy::Overwrite,
        ),
    )
    .await?;
    require(
        reverse_merged.status == TransferStatus::Succeeded
            && reverse_merged.commit_summary.committed_entries() >= 2,
        "reverse remote directory merge did not confirm copied entries",
    )?;
    let reverse_nested = remote_child(&fixture.source_host_id, &reverse_tree_path, "nested")?;
    for (host_id, tree, nested) in [
        (&fixture.host_id, &destination_tree_path, &copied_nested),
        (&fixture.source_host_id, &reverse_tree_path, &reverse_nested),
    ] {
        require(
            read_remote_text(fixture, host_id, tree, "preserve.txt").await? == "target-only"
                && read_remote_text(fixture, host_id, tree, "replace.txt").await?
                    == "from second remote"
                && read_remote_text(fixture, host_id, &endpoint_path(nested)?, "nested.txt")
                    .await?
                    == "nested from second remote",
            "reverse remote directory content differs at one endpoint",
        )?;
    }
    require(
        read_remote_text(
            fixture,
            &fixture.source_host_id,
            &reverse_tree_path,
            "source-only.txt",
        )
        .await?
            == "preserve destination-only content",
        "reverse remote merge removed destination-only content",
    )?;
    Ok(())
}

/// Extracts POSIX paths from the fixture-owned endpoint, preventing tests from concatenating unvalidated remote paths.
///
/// @author kongweiguang
fn endpoint_path(
    endpoint: &FileEndpoint,
) -> Result<kerminal_core::model::files::RemotePath, std::io::Error> {
    match endpoint {
        FileEndpoint::Remote { path, .. } => Ok(path.clone()),
        _ => Err(std::io::Error::other("expected a remote endpoint")),
    }
}

/// Creates text files under the given HostId and isolated directory, keeping remote source and target separately inspectable.
/// The write receipt only needs to confirm success; the exact revision is verified by later read-back assertions.
///
/// @author kongweiguang
async fn write_remote_text(
    fixture: &SftpAcceptanceFixture,
    host_id: &kerminal_core::model::identity::HostId,
    parent: &kerminal_core::model::files::RemotePath,
    name: &str,
    content: &str,
) -> kerminal_core::AppResult<()> {
    fixture
        .files
        .write_text_file(
            CancellationToken::new(),
            WriteTextRequest {
                endpoint: remote_child(host_id, parent, name)?,
                content: content.to_owned(),
                strategy: WriteTextStrategy::CreateNew,
            },
        )
        .await?;
    Ok(())
}

/// Reads small UTF-8 remote files and rejects truncated or binary previews.
///
/// @author kongweiguang
async fn read_remote_text(
    fixture: &SftpAcceptanceFixture,
    host_id: &kerminal_core::model::identity::HostId,
    parent: &kerminal_core::model::files::RemotePath,
    name: &str,
) -> kerminal_core::AppResult<String> {
    let preview = fixture
        .files
        .preview_file(
            CancellationToken::new(),
            remote_child(host_id, parent, name)?,
            1024,
        )
        .await?;
    if preview.binary || preview.truncated {
        return Err(kerminal_core::AppError::invalid(
            "remote test text preview was binary or truncated",
        ));
    }
    String::from_utf8(preview.bytes)
        .map_err(|_| kerminal_core::AppError::invalid("remote test text was not UTF-8"))
}
