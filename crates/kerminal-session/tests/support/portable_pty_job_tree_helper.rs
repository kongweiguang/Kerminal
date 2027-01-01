//! The Windows sub-process probe, compiled and launched in the test temporary directory by `portable_pty_job_list`.
//!
//! @author kongweiguang

use std::env;
use std::fs;
use std::io;
use std::process::Command;
use std::thread;
use std::time::Duration;

/// First, create a thread process that remains active immediately. Then, use files to publish the PID, and systematically expose the race condition that occurs after spawning the Job.
///
/// @author kongweiguang
fn main() {
    if let Err(error) = run() {
        eprintln!("portable-pty Job List helper failed: {error}");
        std::process::exit(1);
    }
}

/// Run the root process or persistent descendant processes based on the phase parameters. Both must be managed by the same Job Object.
///
/// @author kongweiguang
fn run() -> io::Result<()> {
    let stage = env::args_os()
        .nth(1)
        .and_then(|value| value.into_string().ok());
    match stage.as_deref() {
        Some("leaf") => loop {
            thread::sleep(Duration::from_secs(60));
        },
        Some("root") => {
            let marker = env::var_os("KERMINAL_PTY_JOB_MARKER").ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "test marker path is missing")
            })?;
            let child = Command::new(env::current_exe()?).arg("leaf").spawn()?;
            fs::write(marker, child.id().to_string())?;
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected root or leaf stage",
        )),
    }
}
