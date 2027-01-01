//! Development, quality gate and local delivery command entry.
//!
//! @author kongweiguang

mod architecture;
mod artifact_manifest;
mod command;

use std::{env, error::Error, path::PathBuf};

/// Maps CLI arguments to a small set of stable workflows, avoiding CI and local dev maintaining separate command orders.
fn main() {
    if let Err(error) = dispatch(env::args().skip(1).collect()) {
        eprintln!("xtask failed: {error}");
        std::process::exit(1);
    }
}

/// Runs the unified task entry; all subcommands run from the workspace root and inherit the caller's toolchain environment.
fn dispatch(arguments: Vec<String>) -> Result<(), Box<dyn Error>> {
    let root = command::workspace_root()?;
    let Some(task) = arguments.first().map(String::as_str) else {
        return Err("expected a task: architecture, fmt, check, clippy, test, bench, smoke, session-acceptance, package --target <triple>, artifact-manifest, source-fingerprint, ci".into());
    };

    match task {
        "architecture" => architecture::check(&root),
        "fmt" => command::cargo(&root, &["--locked", "fmt", "--all", "--", "--check"]),
        "check" => command::cargo(
            &root,
            &["--locked", "check", "--workspace", "--all-targets"],
        ),
        "clippy" => command::cargo(
            &root,
            &[
                "--locked",
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        ),
        "test" => command::cargo(&root, &["--locked", "test", "--workspace"]),
        "bench" => command::cargo(&root, &["--locked", "bench", "--workspace"]),
        "smoke" => command::run_desktop(&root, true),
        "run" => command::run_desktop(&root, false),
        "session-acceptance" => command::run_session_acceptance(&root, &arguments[1..]),
        "plugin-list-probe" => command::run_plugin_list_probe(&root, &arguments[1..]),
        "package" => {
            let target = parse_package_target(&arguments)?;
            command::package(&root, target)
        }
        "artifact-manifest" => {
            let bundle_dir = arguments
                .get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("target/bundles"));
            let output = arguments
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("target/kerminal-artifacts.json"));
            artifact_manifest::write(&root, &bundle_dir, &output)
        }
        "source-fingerprint" => {
            if arguments.len() != 1 {
                return Err("usage: cargo xtask source-fingerprint".into());
            }
            println!("{}", artifact_manifest::source_fingerprint_json(&root)?);
            Ok(())
        }
        "ci" | "verify" => {
            architecture::check(&root)?;
            command::cargo(&root, &["fmt", "--all", "--", "--check"])?;
            command::cargo(
                &root,
                &[
                    "--locked",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            )?;
            command::cargo(&root, &["--locked", "test", "--workspace"])
        }
        _ => Err(format!("unknown xtask command: {task}").into()),
    }
}

/// Requires packaging calls to pass an explicit Rust target triple, so Mac dual-architecture and CI matrices use the same selection basis.
fn parse_package_target(arguments: &[String]) -> Result<&str, Box<dyn Error>> {
    match (arguments.get(1).map(String::as_str), arguments.get(2)) {
        (Some("--target"), Some(target)) if arguments.len() == 3 => Ok(target),
        _ => Err("usage: cargo xtask package --target <triple>".into()),
    }
}

#[cfg(test)]
#[path = "../tests/unit/package_arguments.rs"]
mod tests;
