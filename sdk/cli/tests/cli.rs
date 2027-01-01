//! Regression from author commands to protocol validation, using temp projects to avoid touching
//! real configuration.
//! @author kongweiguang

use std::{
    fs,
    io::Cursor,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use flate2::{Compression, write::GzEncoder};
use kerminal_plugin_cli::{archive, conformance, windows_crt};
use kerminal_plugin_protocol::{ManifestPolicy, Platform};
use serde_json::json;

/// Build a minimal PE32+ file with the specified imported DLL list, for cross-platform testing of
/// the Windows static CRT gate.
///
/// @author kongweiguang
fn minimal_pe64_with_imports(dll_names: &[&str]) -> Vec<u8> {
    let pe_offset: usize = 0x80;
    let opt_size: usize = 240;
    let section_table_offset = pe_offset + 24 + opt_size;
    let raw_section_offset: usize = 0x200;
    let section_va: u32 = 0x1000;

    let descriptor_table_size = (dll_names.len() + 1) * 20;
    let mut section_data = vec![0u8; descriptor_table_size];
    for (index, dll) in dll_names.iter().enumerate() {
        let name_rva = section_va + section_data.len() as u32;
        section_data.extend_from_slice(dll.as_bytes());
        section_data.push(0);
        let desc_off = index * 20;
        section_data[desc_off..desc_off + 4].copy_from_slice(&1u32.to_le_bytes());
        section_data[desc_off + 12..desc_off + 16].copy_from_slice(&name_rva.to_le_bytes());
        section_data[desc_off + 16..desc_off + 20].copy_from_slice(&1u32.to_le_bytes());
    }

    let mut image = vec![0u8; raw_section_offset + section_data.len()];
    image[0..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&(pe_offset as u32).to_le_bytes());
    image[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");
    image[pe_offset + 6..pe_offset + 8].copy_from_slice(&1u16.to_le_bytes());
    image[pe_offset + 20..pe_offset + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());

    let opt_off = pe_offset + 24;
    image[opt_off..opt_off + 2].copy_from_slice(&0x20bu16.to_le_bytes());
    let imp_dir = opt_off + 120;
    image[imp_dir..imp_dir + 4].copy_from_slice(&section_va.to_le_bytes());
    image[imp_dir + 4..imp_dir + 8].copy_from_slice(&(descriptor_table_size as u32).to_le_bytes());

    let sec = section_table_offset;
    image[sec..sec + 6].copy_from_slice(b".idata");
    let raw_size = section_data.len() as u32;
    image[sec + 8..sec + 12].copy_from_slice(&raw_size.to_le_bytes());
    image[sec + 12..sec + 16].copy_from_slice(&section_va.to_le_bytes());
    image[sec + 16..sec + 20].copy_from_slice(&raw_size.to_le_bytes());
    image[sec + 20..sec + 24].copy_from_slice(&(raw_section_offset as u32).to_le_bytes());

    image[raw_section_offset..].copy_from_slice(&section_data);
    image
}

/// The command inherits the toolchain but fixes the current project, ensuring no implicit
/// dependency on the user config root.
fn cli(root: &Path, arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kerminal-plugin"))
        .current_dir(root)
        .args(arguments)
        .output()
        .expect("CLI should start")
}

struct TestProcess(Child);

impl Drop for TestProcess {
    /// Clean up the test-started CLI even if an assertion fails, letting its process group release
    /// the simulated desktop.
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
/// The no-backend native template forms a repeatable loop through static view copy, host validation,
/// and archiving, with no external JS toolchain dependency.
fn native_template_builds_checks_and_packages() {
    let directory = tempfile::tempdir().unwrap();
    let created = cli(directory.path(), &["create", "acme.notes", "--no-backend"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let project = directory.path().join("acme.notes");
    assert!(project.join(".github/workflows/release.yml").is_file());
    assert!(project.join("resources/views/panel.json").is_file());
    assert!(project.join("resources/l10n/en.json").is_file());
    assert!(!project.join("src/main.rs").exists());
    assert!(!project.join("Cargo.toml").exists());
    assert!(!project.join("package.json").exists());
    assert!(!project.join("src/views.ts").exists());
    assert!(
        !fs::read_to_string(project.join(".gitignore"))
            .unwrap()
            .contains("node_modules")
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(project.join("kerminal-plugin.json")).unwrap()).unwrap();
    assert_eq!(manifest["runtime"]["kind"], "none");
    let built = cli(&project, &["build"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    assert!(!project.join(".kerminal/build/dist/main.js").exists());
    assert!(project.join(".kerminal/build/views/panel.json").is_file());
    let checked = cli(&project, &["check"]);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let packed = cli(&project, &["package"]);
    assert!(
        packed.status.success(),
        "{}",
        String::from_utf8_lossy(&packed.stderr)
    );
    let package = project.join(".kerminal/packages/acme.notes-0.1.0-any.kplugin");
    let checked = cli(&project, &["check", package.to_str().unwrap()]);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert!(!cli(&project, &["package"]).status.success());
    let renamed = project.join("renamed.kplugin");
    fs::copy(&package, &renamed).unwrap();
    assert!(
        !cli(
            &project,
            &["check", renamed.to_str().unwrap(), "--platform", "any"]
        )
        .status
        .success()
    );
}

#[test]
/// The pure Rust CLI's license output declares only its own tool and no longer carries an embedded
/// bundler notice.
fn cli_licenses_prints_notice_without_esbuild() {
    let directory = tempfile::tempdir().unwrap();
    let output = cli(directory.path(), &["--licenses"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("kerminal-plugin CLI"));
    assert!(!text.to_ascii_lowercase().contains("esbuild"));
}

/// Recursively copy the local SDK directory skipping build artifacts, for the isolated build test to
/// verify real `.kerminal-sdk/` resolution.
fn copy_directory_without_target(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let file_name = entry.file_name();
        if file_name == "target" || file_name == ".kerminal" {
            continue;
        }
        let from = entry.path();
        let to = destination.join(&file_name);
        if entry.file_type().unwrap().is_dir() {
            copy_directory_without_target(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

/// Prepare a local `.kerminal-sdk/` inside the test plugin directory containing a root `Cargo.toml`
/// and `sdk/{protocol,rust}`, verifying the template `Cargo.toml` lets Cargo use
/// `.kerminal-sdk/Cargo.toml` as the SDK workspace root upward without path changes.
fn stage_local_kerminal_sdk(project: &Path) {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root_manifest = fs::read_to_string(workspace_root.join("Cargo.toml")).unwrap();
    let package_section = root_manifest
        .split_once("[workspace.package]")
        .expect("root Cargo.toml must contain [workspace.package]")
        .1;
    let end = ["\n[profile.", "\n[patch."]
        .into_iter()
        .filter_map(|marker| package_section.find(marker))
        .min()
        .unwrap_or(package_section.len());
    let filtered_body = package_section[..end]
        .lines()
        .filter(|line| !line.contains("path = \"crates/"))
        .collect::<Vec<_>>()
        .join("\n");
    let sdk_root = project.join(".kerminal-sdk");
    fs::create_dir_all(sdk_root.join("sdk")).unwrap();
    let sdk_manifest = format!(
        "[workspace]\nresolver = \"3\"\nmembers = [\"sdk/protocol\", \"sdk/rust\"]\n\n[workspace.package]{filtered_body}\n"
    );
    fs::write(sdk_root.join("Cargo.toml"), sdk_manifest).unwrap();
    copy_directory_without_target(
        &workspace_root.join("sdk/protocol"),
        &sdk_root.join("sdk/protocol"),
    );
    copy_directory_without_target(&workspace_root.join("sdk/rust"), &sdk_root.join("sdk/rust"));
    // Reuse the main repository's Cargo.lock as the offline resolution baseline, preventing an
    // offline test from finding no cached replacement version after an upstream transitive
    // dependency is yanked.
    fs::copy(
        workspace_root.join("Cargo.lock"),
        project.join("Cargo.lock"),
    )
    .unwrap();
}

#[test]
/// The default template generates a Rust Sidecar, verifying the template really uses the SDK,
/// manifest version, and an independent target.
fn sidecar_template_builds_with_manifest_identity() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        cli(directory.path(), &["create", "acme.sidecar"])
            .status
            .success()
    );
    let project = directory.path().join("acme.sidecar");
    assert!(project.join("src/main.rs").is_file());
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(project.join("kerminal-plugin.json")).unwrap()).unwrap();
    assert_eq!(manifest["runtime"]["kind"], "sidecar");
    let cargo_path = project.join("Cargo.toml");
    let cargo = fs::read_to_string(&cargo_path).unwrap();
    assert!(cargo.contains("kerminal-plugin-sdk"));
    assert!(cargo.contains(".kerminal-sdk/sdk/rust"));
    assert!(cargo.contains("exclude = [\".kerminal-sdk\"]"));
    let cargo_config = fs::read_to_string(project.join(".cargo/config.toml")).unwrap();
    assert!(cargo_config.contains("target-feature=+crt-static"));
    // The test does not access the network to create a remote clone; construct a real .kerminal-sdk
    // layout containing Cargo.toml and sdk/ inside the project.
    stage_local_kerminal_sdk(&project);
    let manifest_path = project.join("kerminal-plugin.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["version"] = json!("0.2.3");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kerminal-plugin"))
        .current_dir(&project)
        .arg("build")
        .env("CARGO_NET_OFFLINE", "true")
        .env(
            "CARGO_TARGET_DIR",
            directory.path().join("unrelated-target"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let executable = project.join(".kerminal/build/bin").join(if cfg!(windows) {
        "sidecar.exe"
    } else {
        "sidecar"
    });
    assert!(project.join(".kerminal/build/views/panel.json").is_file());
    assert!(conformance::run(&executable, "acme.sidecar", "0.2.3", false).is_ok());
    assert!(!directory.path().join("unrelated-target").exists());
}

#[test]
/// A resource validation failure must not replace the previous valid view; only dev mode may safely
/// continue using it.
fn failed_build_keeps_previous_package() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        cli(directory.path(), &["create", "acme.notes", "--no-backend"])
            .status
            .success()
    );
    let project = directory.path().join("acme.notes");
    assert!(cli(&project, &["build"]).status.success());
    let artifact = project.join(".kerminal/build/views/panel.json");
    let previous = fs::read(&artifact).unwrap();
    fs::write(project.join("resources/views/panel.json"), b"{invalid").unwrap();
    assert!(!cli(&project, &["build"]).status.success());
    assert_eq!(fs::read(artifact).unwrap(), previous);
    assert!(cli(&project, &["check"]).status.success());
}

#[test]
/// After the marker is replaced, the original directory must not be overwritten, even if the
/// original artifact and marker are still regular files.
fn build_refuses_foreign_owner_marker() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        cli(directory.path(), &["create", "acme.notes", "--no-backend"])
            .status
            .success()
    );
    let project = directory.path().join("acme.notes");
    assert!(cli(&project, &["build"]).status.success());
    let artifact = project.join(".kerminal/build/views/panel.json");
    let before = fs::read(&artifact).unwrap();
    let marker = project.join(".kerminal/build-owner");
    fs::write(&marker, b"foreign marker").unwrap();
    assert!(!cli(&project, &["build"]).status.success());
    assert_eq!(fs::read(artifact).unwrap(), before);
    assert_eq!(fs::read(marker).unwrap(), b"foreign marker");
}

#[test]
/// A platform asset carries only the current Sidecar and can be passed directly to the same
/// protocol validation entry.
fn sidecar_package_contains_only_target_executable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("input");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("kerminal-plugin.json"), serde_json::to_vec(&json!({
        "schema":1,"id":"acme.plugin","name":{"en":"Plugin"},"description":{"en":"Test"},
        "version":"1.0.0","api":"^1.0","publisher":"acme",
        "runtime":{"kind":"sidecar","main":{"windows-x86_64":"bin/windows.exe","linux-x86_64":"bin/linux"}},
        "contributes":{},"views":{}
    })).unwrap()).unwrap();
    fs::write(
        root.join("bin/windows.exe"),
        minimal_pe64_with_imports(&["KERNEL32.dll", "ntdll.dll"]),
    )
    .unwrap();
    fs::write(root.join("bin/linux"), b"linux").unwrap();
    let output = directory.path().join("out");
    let path = archive::package(
        &root,
        &output,
        Platform::WindowsX86_64,
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let unpacked = archive::unpack(&path).unwrap();
    assert!(unpacked.path().join("bin/windows.exe").is_file());
    assert!(!unpacked.path().join("bin/linux").exists());
    assert!(
        archive::check(
            &path,
            Some(Platform::WindowsX86_64),
            ManifestPolicy::ThirdParty
        )
        .is_ok()
    );
    assert!(
        archive::check(
            &path,
            Some(Platform::LinuxX86_64),
            ManifestPolicy::ThirdParty
        )
        .is_err()
    );
}

#[test]
/// The archive itself must reject links, traversal, and ancestor directory case aliases, not rely on
/// post-unpack manifest remediation.
fn archive_rejects_links_traversal_and_case_aliases() {
    let directory = tempfile::tempdir().unwrap();
    for variant in ["link", "traversal", "case"] {
        let path = directory.path().join(format!("{variant}.kplugin"));
        let file = fs::File::create(&path).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(encoder);
        match variant {
            "link" => {
                let mut header = tar::Header::new_ustar();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_link_name("outside").unwrap();
                header.set_cksum();
                builder
                    .append_data(&mut header, "link", Cursor::new([]))
                    .unwrap();
            }
            "traversal" => {
                let mut header = tar::Header::new_ustar();
                header.set_path("safe").unwrap();
                header.as_mut_bytes()[..8].copy_from_slice(b"../evil\0");
                header.set_size(0);
                header.set_cksum();
                builder.append(&header, Cursor::new([])).unwrap();
            }
            _ => {
                for name in ["Dir/one", "dir/two"] {
                    let mut header = tar::Header::new_ustar();
                    header.set_size(1);
                    header.set_cksum();
                    builder
                        .append_data(&mut header, name, Cursor::new(b"x"))
                        .unwrap();
                }
            }
        }
        builder.into_inner().unwrap().finish().unwrap();
        assert!(archive::unpack(&path).is_err(), "{variant} must fail");
    }
}

#[test]
/// Template identity and target directory are constrained by the protocol and no-clobber rules;
/// legacy and unknown templates are explicitly rejected.
fn create_rejects_invalid_ids_and_existing_targets() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        !cli(directory.path(), &["create", "../escape"])
            .status
            .success()
    );
    let legacy = cli(
        directory.path(),
        &["create", "acme.legacy", "--template", "sidecar-rust"],
    );
    assert!(!legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("--no-backend"));
    let webview = cli(
        directory.path(),
        &["create", "acme.web", "--template", "webview"],
    );
    assert!(!webview.status.success());
    assert!(String::from_utf8_lossy(&webview.stderr).contains("--template native"));
    assert!(
        !cli(
            directory.path(),
            &["create", "acme.unknown", "--template", "script"]
        )
        .status
        .success()
    );
    assert!(
        cli(
            directory.path(),
            &["create", "acme.test", "--template", "native"]
        )
        .status
        .success()
    );
    let project = directory.path().join("acme.test");
    let before = fs::read(project.join("kerminal-plugin.json")).unwrap();
    assert!(
        !cli(directory.path(), &["create", "acme.test"])
            .status
            .success()
    );
    assert_eq!(
        before,
        fs::read(project.join("kerminal-plugin.json")).unwrap()
    );
    let empty = directory.path().join("empty");
    fs::create_dir(&empty).unwrap();
    assert!(
        !cli(
            directory.path(),
            &["create", "acme.other", "--out", "empty"]
        )
        .status
        .success()
    );
    assert!(empty.is_dir());
    assert_eq!(fs::read_dir(empty).unwrap().count(), 0);
}

#[test]
/// Test the real Sidecar process, covering normal mode, the dedicated stress probe, and a wrong
/// identity.
fn conformance_verifies_protocol_and_fixture_probes() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join(if cfg!(windows) {
        "fixture.exe"
    } else {
        "fixture"
    });
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/conformance_fixture.rs");
    let compiled = Command::new("rustc")
        .args(["--edition", "2024"])
        .arg(source)
        .arg("-o")
        .arg(&executable)
        .status()
        .unwrap();
    assert!(compiled.success());
    assert!(conformance::run(&executable, "acme.test", "1.0.0", false).is_ok());
    assert!(conformance::run(&executable, "acme.test", "1.0.0", true).is_ok());
    assert!(conformance::run(&executable, "acme.wrong", "1.0.0", false).is_err());
}

#[test]
/// Use a windowless desktop stub to verify real watching, the isolated config root, the reload
/// file, and cleanup after process exit.
fn dev_reloads_changed_source_in_an_isolated_root() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        cli(directory.path(), &["create", "acme.notes", "--no-backend"])
            .status
            .success()
    );
    let project = directory.path().join("acme.notes");
    let fixture = directory.path().join(if cfg!(windows) {
        "desktop.exe"
    } else {
        "desktop"
    });
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/dev_fixture.rs");
    assert!(
        Command::new("rustc")
            .args(["--edition", "2024"])
            .arg(source)
            .arg("-o")
            .arg(&fixture)
            .status()
            .unwrap()
            .success()
    );
    let control = directory.path().join("control");
    fs::create_dir(&control).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_kerminal-plugin"))
        .current_dir(&project)
        .args(["dev", "--kerminal"])
        .arg(&fixture)
        .env("KERMINAL_DEV_TEST_CONTROL", &control)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut process = TestProcess(child);
    let deadline = Instant::now() + Duration::from_secs(25);
    let ready = control.join("root.txt");
    while !ready.exists() && Instant::now() < deadline {
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "dev exited before desktop started"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ready.is_file(), "dev did not start the desktop fixture");
    let source = project.join("resources/views/panel.json");
    let reload = control.join("reload.json");
    let mut attempt = 0;
    while !reload.exists() && Instant::now() < deadline {
        let updated = json!({
            "schema": 1,
            "data": { "attempt": attempt },
            "root": {
                "type": "text",
                "text": "%panel.body%"
            }
        });
        fs::write(&source, serde_json::to_vec_pretty(&updated).unwrap()).unwrap();
        attempt += 1;
        thread::sleep(Duration::from_millis(400));
    }
    assert!(reload.is_file(), "dev did not publish a reload");
    while process.0.try_wait().unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        process
            .0
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    );
    let payload: serde_json::Value = serde_json::from_slice(&fs::read(reload).unwrap()).unwrap();
    assert!(
        payload["generation"]
            .as_u64()
            .is_some_and(|generation| generation > 0)
    );
    assert!(Path::new(payload["plugin_dir"].as_str().unwrap()).is_absolute());
    let isolated_root = fs::read_to_string(ready).unwrap();
    assert!(!Path::new(&isolated_root).exists());
}

#[test]
/// The Oneshot template generates a single-execution manifest and entry, verifying build, check,
/// platform packaging, and the conformance round trip.
fn oneshot_template_builds_checks_packages_and_passes_conformance() {
    let directory = tempfile::tempdir().unwrap();
    assert!(
        !cli(
            directory.path(),
            &["create", "acme.conflict", "--no-backend", "--oneshot"]
        )
        .status
        .success()
    );
    let created = cli(directory.path(), &["create", "acme.oneshot", "--oneshot"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let project = directory.path().join("acme.oneshot");
    assert!(project.join("src/main.rs").is_file());
    assert!(project.join("Cargo.toml").is_file());
    let cargo = fs::read_to_string(project.join("Cargo.toml")).unwrap();
    assert!(cargo.contains("exclude = [\".kerminal-sdk\"]"));
    let cargo_config = fs::read_to_string(project.join(".cargo/config.toml")).unwrap();
    assert!(cargo_config.contains("target-feature=+crt-static"));
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(project.join("kerminal-plugin.json")).unwrap()).unwrap();
    assert_eq!(manifest["runtime"]["kind"], "oneshot");
    assert_eq!(manifest["runtime"]["timeout_ms"], 30_000);
    assert_eq!(manifest["contributes"]["mcp_tools"][0]["name"], "ping");

    let built = Command::new(env!("CARGO_BIN_EXE_kerminal-plugin"))
        .current_dir(&project)
        .arg("build")
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let executable = project.join(".kerminal/build/bin").join(if cfg!(windows) {
        "oneshot.exe"
    } else {
        "oneshot"
    });
    assert!(executable.is_file());
    assert!(cli(&project, &["check"]).status.success());
    assert!(cli(&project, &["package"]).status.success());
    let current_platform = kerminal_plugin_cli::platform_name(
        Platform::current().expect("current platform supported"),
    )
    .unwrap();
    let package = project.join(format!(
        ".kerminal/packages/acme.oneshot-0.1.0-{current_platform}.kplugin"
    ));
    assert!(package.is_file());
    assert!(
        cli(&project, &["check", package.to_str().unwrap()])
            .status
            .success()
    );
    assert!(conformance::run_oneshot(&executable, "acme.oneshot", Some(30_000)).is_ok());
    assert!(
        cli(&project, &["conformance", executable.to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        !cli(
            &project,
            &[
                "conformance",
                executable.to_str().unwrap(),
                "--oneshot",
                "--fixture-mode"
            ]
        )
        .status
        .success()
    );
}

#[test]
/// A Oneshot platform asset likewise carries only the target platform binary and preserves the
/// optional `timeout_ms` contract validation.
fn oneshot_package_contains_only_target_executable() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("input");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join("kerminal-plugin.json"),
        serde_json::to_vec(&json!({
            "schema": 1,
            "id": "acme.oneshot",
            "name": {"en": "Oneshot Plugin"},
            "description": {"en": "Oneshot Test"},
            "version": "1.0.0",
            "api": "^1.0",
            "publisher": "acme",
            "runtime": {
                "kind": "oneshot",
                "main": {
                    "windows-x86_64": "bin/win-oneshot.exe",
                    "linux-x86_64": "bin/linux-oneshot"
                },
                "timeout_ms": 5000
            },
            "contributes": {},
            "views": {}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("bin/win-oneshot.exe"),
        minimal_pe64_with_imports(&["KERNEL32.dll"]),
    )
    .unwrap();
    fs::write(root.join("bin/linux-oneshot"), b"linux").unwrap();
    let output = directory.path().join("out");
    let path = archive::package(
        &root,
        &output,
        Platform::WindowsX86_64,
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    let unpacked = archive::unpack(&path).unwrap();
    assert!(unpacked.path().join("bin/win-oneshot.exe").is_file());
    assert!(!unpacked.path().join("bin/linux-oneshot").exists());
    assert!(
        archive::check(
            &path,
            Some(Platform::WindowsX86_64),
            ManifestPolicy::ThirdParty
        )
        .is_ok()
    );
    assert!(
        archive::check(
            &path,
            Some(Platform::LinuxX86_64),
            ManifestPolicy::ThirdParty
        )
        .is_err()
    );
}

#[test]
/// Windows CRT static-link flag injection respects Cargo environment variable priority and does not
/// override the caller's existing compile arguments.
///
/// @author kongweiguang
fn windows_crt_rustflags_injection_respects_cargo_precedence() {
    use std::collections::BTreeMap;

    let empty = BTreeMap::new();
    assert_eq!(
        windows_crt::resolve_windows_crt_rustflags(Platform::LinuxX86_64, &empty),
        None
    );
    assert_eq!(
        windows_crt::resolve_windows_crt_rustflags(Platform::WindowsX86_64, &empty),
        Some((
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS".to_owned(),
            "-C target-feature=+crt-static".to_owned()
        ))
    );

    let with_rustflags = BTreeMap::from([("RUSTFLAGS".to_owned(), "-D warnings".to_owned())]);
    assert_eq!(
        windows_crt::resolve_windows_crt_rustflags(Platform::WindowsX86_64, &with_rustflags),
        Some((
            "RUSTFLAGS".to_owned(),
            "-D warnings -C target-feature=+crt-static".to_owned()
        ))
    );

    let with_encoded = BTreeMap::from([(
        "CARGO_ENCODED_RUSTFLAGS".to_owned(),
        "-D\x1fwarnings".to_owned(),
    )]);
    assert_eq!(
        windows_crt::resolve_windows_crt_rustflags(Platform::WindowsAarch64, &with_encoded),
        Some((
            "CARGO_ENCODED_RUSTFLAGS".to_owned(),
            "-D\x1fwarnings\x1f-C\x1ftarget-feature=+crt-static".to_owned()
        ))
    );

    let already_static = BTreeMap::from([(
        "RUSTFLAGS".to_owned(),
        "-C target-feature=+crt-static".to_owned(),
    )]);
    assert_eq!(
        windows_crt::resolve_windows_crt_rustflags(Platform::WindowsX86_64, &already_static),
        None
    );
}

#[test]
/// `kerminal-plugin check/package` must intercept Windows plugin packages that dynamically import
/// VC++ runtime DLLs such as `VCRUNTIME140.dll`.
///
/// @author kongweiguang
fn package_and_check_reject_windows_dynamic_vc_crt_binary() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("input");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join("kerminal-plugin.json"),
        serde_json::to_vec(&json!({
            "schema": 1,
            "id": "acme.dynamic",
            "name": {"en": "Dynamic CRT Plugin"},
            "description": {"en": "Dynamic CRT Test"},
            "version": "1.0.0",
            "api": "^1.0",
            "publisher": "acme",
            "runtime": {
                "kind": "sidecar",
                "main": {
                    "windows-x86_64": "bin/sidecar.exe"
                }
            },
            "contributes": {},
            "views": {}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("bin/sidecar.exe"),
        minimal_pe64_with_imports(&["KERNEL32.dll", "VCRUNTIME140.dll", "MSVCP140.dll"]),
    )
    .unwrap();

    let check_error = archive::check(&root, None, ManifestPolicy::ThirdParty)
        .expect_err("dynamic VC++ CRT imports must fail check");
    let message = check_error.to_string();
    assert!(message.contains("VCRUNTIME140.dll"));
    assert!(message.contains("+crt-static"));

    let output = directory.path().join("out");
    let package_error = archive::package(
        &root,
        &output,
        Platform::WindowsX86_64,
        ManifestPolicy::ThirdParty,
    )
    .expect_err("dynamic VC++ CRT imports must fail package");
    assert!(package_error.to_string().contains("VCRUNTIME140.dll"));

    fs::write(root.join("bin/sidecar.exe"), b"not-a-valid-pe").unwrap();
    assert!(
        archive::check(
            &root,
            Some(Platform::WindowsX86_64),
            ManifestPolicy::ThirdParty
        )
        .is_err()
    );
}
