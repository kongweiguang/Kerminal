//! The sub-process mode used in regression testing of the pipe process tree.
//!
//! @author kongweiguang

use std::{
    env, fs, io,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

pub(crate) const PROCESS_HELPER_ROLE: &str = "KERM_PROCESS_TREE_HELPER_ROLE";
pub(crate) const PROCESS_HELPER_PID_FILE: &str = "KERM_PROCESS_TREE_HELPER_PID_FILE";
pub(crate) const PROCESS_HELPER_FAILURE_FILE: &str = "KERM_PROCESS_TREE_HELPER_FAILURE_FILE";
pub(crate) const PROCESS_HELPER_STDOUT_MODE: &str = "KERM_PROCESS_TREE_HELPER_STDOUT_MODE";
pub(crate) const PROCESS_HELPER_STAGE_FILE: &str = "KERM_PROCESS_TREE_HELPER_STAGE_FILE";

/// In the dedicated testing phase, act as either a root node or a leaf node. The root node only needs to set certain fixed markers, to prevent ConPTY from overwriting the startup progress.
///
/// @author kongweiguang
pub(crate) fn run_helper_mode() -> io::Result<()> {
    let result = match env::var(PROCESS_HELPER_ROLE).as_deref() {
        Ok("root") => {
            write_helper_stage("root-entered")?;
            spawn_leaf_and_wait()
        }
        Ok("leaf") => wait_forever(),
        _ => Ok(()),
    };

    if let Err(error) = &result
        && let Some(path) = env::var_os(PROCESS_HELPER_FAILURE_FILE)
    {
        let raw_os_error = error
            .raw_os_error()
            .map_or_else(|| "none".to_owned(), |code| code.to_string());
        let diagnostic = format!("kind={:?};raw_os_error={raw_os_error}", error.kind());
        let _ = fs::write(path, diagnostic);
    }

    result
}

/// Let the root immediately derive the leaf; the PID is fully written to the temporary file in the
/// same directory and then released atomically, preventing the parent test from reading an empty
/// file. The fixed stage handles are distinguished by whether libtest has not been tested,
/// CreateProcess encounters an issue, or the PID is released. When the ConPTY root standard handle
/// is NUL, it uses NUL instead.
///
/// @author kongweiguang
fn spawn_leaf_and_wait() -> io::Result<()> {
    let pid_file = env::var_os(PROCESS_HELPER_PID_FILE).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "process helper PID file is missing",
        )
    })?;
    write_helper_stage("pid-path-read")?;
    let executable = env::current_exe()?;
    write_helper_stage("program-resolved")?;
    let stdout = match env::var(PROCESS_HELPER_STDOUT_MODE).as_deref() {
        Ok("null") => Stdio::null(),
        _ => Stdio::inherit(),
    };
    write_helper_stage("before-leaf-spawn")?;
    let mut child = Command::new(executable)
        .args([
            "--exact",
            "process_tree_spawn::process_tree_spawn_helper",
            "--nocapture",
        ])
        .env(PROCESS_HELPER_ROLE, "leaf")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()?;
    write_helper_stage("leaf-created")?;
    let pid_file = Path::new(&pid_file);
    if let Err(error) = publish_pid_file(pid_file, child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    write_helper_stage("pid-published")?;
    wait_forever()
}

/// First, write the complete PID into a new file in the same directory. Then, rename the file to avoid readers misunderstanding the created/truncated files as damaged content.
///
/// @author kongweiguang
fn publish_pid_file(path: &Path, pid: u32) -> io::Result<()> {
    let pending_path = path.with_extension("pid-pending");
    let mut pending_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending_path)?;
    let pid_text = pid.to_string();
    let write_result = pending_file.write_all(pid_text.as_bytes());
    drop(pending_file);
    if let Err(error) = write_result {
        return Err(remove_pending_pid_after_error(&pending_path, error));
    }

    if let Err(error) = fs::rename(&pending_path, path) {
        return Err(remove_pending_pid_after_error(&pending_path, error));
    }
    Ok(())
}

/// In case of failure, try to clean up the staging files involved. Additionally, keep track of the release errors and explicitly add a category indicating the failure reason.
///
/// @author kongweiguang
fn remove_pending_pid_after_error(path: &Path, publish_error: io::Error) -> io::Error {
    match fs::remove_file(path) {
        Ok(()) => publish_error,
        Err(cleanup_error) if cleanup_error.kind() == io::ErrorKind::NotFound => publish_error,
        Err(cleanup_error) => io::Error::other(format!(
            "PID publication failed ({publish_error}); pending-file cleanup failed ({:?})",
            cleanup_error.kind()
        )),
    }
}

/// The results of the predefined stages are written to the independent sidecar. Any failure in the writing process must be reported properly, to avoid misdiagnosing successful stages due to incomplete data.
///
/// @author kongweiguang
fn write_helper_stage(stage: &'static str) -> io::Result<()> {
    if let Some(path) = env::var_os(PROCESS_HELPER_STAGE_FILE) {
        fs::write(path, stage)?;
    }
    Ok(())
}

/// Keep the helper alive until the test is successful. Otherwise, the entire process group or job will be terminated.
fn wait_forever() -> io::Result<()> {
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}
