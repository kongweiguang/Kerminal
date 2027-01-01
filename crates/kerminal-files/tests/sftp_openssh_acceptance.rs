//! Use the task-specific OpenSSH internal-sftp mechanism to verify the authenticity of the files and the transmission process.
//!
//! For details on environmental contracts and boundary cleaning, please refer to
//! support/sftp_acceptance/. Comprehensive scenarios can be filtered precisely using
//! sftp_openssh_file_transfer_editor_and_resume. The permissions for local source links are
//! explicitly verified by sftp_openssh_local_source_symlink_policy, thereby avoiding issues where
//! platform permissions are insufficient, which could potentially obscure remote protocol
//! scenarios.
//!
//! @author kongweiguang

#[path = "support/sftp_acceptance/mod.rs"]
mod sftp_acceptance;
mod support;

use std::io;

use sftp_acceptance::{
    AcceptanceResult, OpenSshFixtureConfig, SftpAcceptanceFixture,
    exercise_local_source_symlink_policy, exercise_sftp, prepare_target_workspace, run_stage,
};

/// Simulate real OpenSSH file/transfer scenarios to avoid covering up any evidence of failure during cleanup processes in case the simulations fail.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the task-private OpenSSH internal-sftp fixture; see support/sftp_acceptance"]
async fn sftp_openssh_file_transfer_editor_and_resume() -> AcceptanceResult {
    let config = run_stage("fixture.validate_environment", async {
        OpenSshFixtureConfig::from_environment()
    })
    .await?;
    let fixture = run_stage("fixture.construct_services", async {
        SftpAcceptanceFixture::new(&config)
    })
    .await?;
    let exercise = run_stage("scenario.all", exercise_sftp(&fixture)).await;
    let cleanup = run_stage("fixture.cleanup", fixture.cleanup()).await;
    match (exercise, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(exercise_error), Ok(())) => Err(exercise_error),
        (Ok(()), Err(cleanup_error)) => Err(cleanup_error),
        (Err(exercise_error), Err(cleanup_error)) => Err(io::Error::other(format!(
            "SFTP scenario failed ({exercise_error}); fixture cleanup also failed ({cleanup_error})"
        ))
        .into()),
    }
}

/// Verify the local source link policy separately to avoid blocking the mtime in the main comprehensive use case due to missing local permissions and issues with remote links.
///
/// @author kongweiguang
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the task-private OpenSSH fixture and local file-symlink privileges; permission failures are intentionally visible"]
async fn sftp_openssh_local_source_symlink_policy() -> AcceptanceResult {
    let config = run_stage("fixture.validate_environment", async {
        OpenSshFixtureConfig::from_environment()
    })
    .await?;
    let fixture = run_stage("fixture.construct_services", async {
        SftpAcceptanceFixture::new(&config)
    })
    .await?;
    let preparation = run_stage(
        "workspace.create_target",
        prepare_target_workspace(&fixture),
    )
    .await;
    let exercise = match preparation {
        Ok(()) => {
            run_stage(
                "scenario.local_source_symlink_policy",
                exercise_local_source_symlink_policy(&fixture),
            )
            .await
        }
        Err(error) => Err(error),
    };
    let cleanup = run_stage("fixture.cleanup", fixture.cleanup()).await;
    match (exercise, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(exercise_error), Ok(())) => Err(exercise_error),
        (Ok(()), Err(cleanup_error)) => Err(cleanup_error),
        (Err(exercise_error), Err(cleanup_error)) => Err(io::Error::other(format!(
            "local source symlink scenario failed ({exercise_error}); fixture cleanup also failed ({cleanup_error})"
        ))
        .into()),
    }
}
