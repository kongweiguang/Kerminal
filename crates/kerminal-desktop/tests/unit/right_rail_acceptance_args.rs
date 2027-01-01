//! Acceptance submodes must be mutually exclusive, avoiding specialty results mislabeled as full acceptance.
//!
//! @author kongweiguang

use super::{
    LOCAL_AGENT_CAPTURE_MODE, absolute_agent_continuity_output_base, parse_options,
    read_fixture_manifest_from, resolve_fixture_local_files_root, resolve_local_agent_shell,
    toml_basic_string, write_local_agent_profile_with_shell,
};
use std::ffi::OsString;
use std::{fs, path::Path};

/// Native activity activation allows only SetActiveWindow/SetFocus on a private desktop; foreground/input injection paths are forbidden.
///
/// @author kongweiguang
#[test]
fn acceptance_activation_avoids_foreground_and_input_injection() {
    let source = include_str!("../acceptance/right_rail_acceptance.rs");
    for forbidden in [
        "window.activate_window(",
        "SendInput",
        "SetForegroundWindow",
        "SwitchDesktop",
        "AttachThreadInput",
    ] {
        assert!(
            !source.contains(forbidden),
            "acceptance activation must not use {forbidden}"
        );
    }
    assert!(source.contains("SetActiveWindow"));
    assert!(source.contains("SetFocus"));
    assert!(source.contains("focus: false"));
}

/// Each individual submode can still combine window parameters, preventing new specialty entries from affecting existing command lines.
///
/// @author kongweiguang
#[test]
fn each_submode_accepts_window_options() {
    for mode in [
        "--capture-only",
        "--functional-only",
        "--sftp-functional-only",
        "--agent-continuity-only",
    ] {
        let options =
            parse_options([mode, "--width", "1020", "--height", "720"].map(OsString::from))
                .expect("a single submode is valid");
        assert_eq!(options.window_width, Some(1020));
        assert_eq!(options.window_height, Some(720));
        assert_eq!(options.capture_only, mode == "--capture-only");
        assert_eq!(options.functional_only, mode == "--functional-only");
        assert_eq!(
            options.sftp_functional_only,
            mode == "--sftp-functional-only"
        );
        assert_eq!(
            options.agent_continuity_only,
            mode == "--agent-continuity-only"
        );
    }
}

/// Reject duplicates or mixes in any order, preventing specialty results mislabeled as full acceptance.
///
/// @author kongweiguang
#[test]
fn submodes_reject_duplicates_and_mixed_pairs() {
    let modes = [
        "--capture-only",
        "--functional-only",
        "--sftp-functional-only",
        "--agent-continuity-only",
    ];
    for first in modes {
        for second in modes {
            assert!(parse_options([first, second].map(OsString::from)).is_err());
        }
    }
}

/// The two cold-restart phases each occupy one mode and cannot combine with any existing specialty or with each other.
///
/// @author kongweiguang
#[test]
fn restart_submodes_are_exclusive() {
    let prepare =
        parse_options(["--transfer-restart-prepare"].map(OsString::from)).expect("prepare mode");
    assert!(prepare.transfer_restart_prepare);
    let previous = std::env::temp_dir().join("restart-example");
    let verify = parse_options([
        OsString::from("--transfer-restart-verify"),
        previous.clone().into_os_string(),
    ])
    .expect("verify mode");
    assert_eq!(verify.transfer_restart_verify, Some(previous.clone()));
    assert!(parse_options(["--transfer-restart-verify"].map(OsString::from)).is_err());
    for other in [
        "--capture-only",
        "--functional-only",
        "--sftp-functional-only",
        "--agent-continuity-only",
        "--transfer-restart-prepare",
    ] {
        assert!(parse_options(["--transfer-restart-prepare", other].map(OsString::from)).is_err());
        assert!(parse_options([other, "--transfer-restart-prepare"].map(OsString::from)).is_err());
        assert!(
            parse_options([
                OsString::from(other),
                OsString::from("--transfer-restart-verify"),
                previous.clone().into_os_string(),
            ])
            .is_err()
        );
        assert!(
            parse_options([
                OsString::from("--transfer-restart-verify"),
                previous.clone().into_os_string(),
                OsString::from(other),
            ])
            .is_err()
        );
    }
    assert!(
        parse_options([
            OsString::from("--transfer-restart-verify"),
            previous.clone().into_os_string(),
            OsString::from("--transfer-restart-verify"),
            previous.into_os_string(),
        ])
        .is_err()
    );
}

/// The Agent-only continuity entry must use a fresh local config and cannot mix with fixture manifest, config directory, or long host names.
///
/// @author kongweiguang
#[test]
fn agent_continuity_mode_rejects_fixture_inputs_in_any_order() {
    let manifest = std::env::temp_dir().join("agent-continuity-manifest.json");
    for arguments in [
        vec![
            OsString::from("--agent-continuity-only"),
            OsString::from("--fixture-config-dir"),
            OsString::from("fixture-config"),
        ],
        vec![
            OsString::from("--fixture-config-dir"),
            OsString::from("fixture-config"),
            OsString::from("--agent-continuity-only"),
        ],
        vec![
            OsString::from("--fixture-manifest"),
            manifest.into_os_string(),
            OsString::from("--agent-continuity-only"),
        ],
    ] {
        assert!(parse_options(arguments).is_err());
    }

    let options = parse_options(["--agent-continuity-only"].map(OsString::from))
        .expect("standalone local agent mode");
    assert!(options.agent_continuity_only);
    assert!(options.fixture_config_directory.is_none());
    assert!(options.fixture_manifest.is_none());
    assert_eq!(
        LOCAL_AGENT_CAPTURE_MODE,
        "native_local_agent_continuity_same_tab_split_without_fixture"
    );
}

/// Local Agent acceptance config must default to pwsh 7, explicitly load no user profile, and constrain the PTY start to
/// this round's isolated output directory; KnownFolder does not honor env redirection, and profile cwd is the tighten-able start boundary.
///
/// @author kongweiguang
#[test]
fn local_agent_profile_selects_pwsh7_without_profile_and_isolated_cwd() {
    let directory = tempfile::tempdir().expect("temporary profile directory");
    let path = directory.path().join("agent-continuity-local.toml");
    let cwd = directory.path().join("isolated cwd");
    fs::create_dir(&cwd).expect("temporary working directory");
    write_local_agent_profile_with_shell(&path, &cwd, "pwsh.exe")
        .expect("write local agent profile");
    let document = fs::read_to_string(path).expect("read local agent profile");
    assert!(document.contains("shell = \"pwsh.exe\""));
    assert!(document.contains("\"-NoLogo\", \"-NoProfile\""));
    assert!(document.contains("is_default = true"));
    assert!(!document.contains("powershell.exe"));
    assert!(
        document.contains(&format!(
            "cwd = {}",
            toml_basic_string(cwd.to_str().expect("temporary cwd is valid UTF-8"))
        )),
        "profile cwd must escape the isolated working directory as a TOML basic string"
    );
}

/// Explicit absolute pwsh paths must be written escaped as TOML basic strings, avoiding child PATH searches hitting
/// a Store alias or other same-name shim; the default when omitted still stays pwsh.exe, preserving normal local launch.
///
/// @author kongweiguang
#[test]
fn local_agent_profile_uses_explicit_pwsh_path() {
    let directory = tempfile::tempdir().expect("temporary profile directory");
    let path = directory.path().join("agent-continuity-local.toml");
    let cwd = directory.path().join("isolated cwd");
    fs::create_dir(&cwd).expect("temporary working directory");
    let shell = r"C:\Program Files\PowerShell\7\pwsh.exe";
    write_local_agent_profile_with_shell(&path, &cwd, shell).expect("write local agent profile");
    let document = fs::read_to_string(path).expect("read local agent profile");
    assert!(
        document.contains(&format!("shell = {}", toml_basic_string(shell))),
        "explicit shell must be escaped as a TOML basic string"
    );
    assert!(document.contains("\"-NoLogo\", \"-NoProfile\""));
    assert!(document.contains("is_default = true"));
}

/// Explicit shell must be an absolute path; omitted/blank keeps pwsh.exe, relative paths fail closed.
///
/// @author kongweiguang
#[test]
fn local_agent_profile_shell_resolution_is_fail_closed() {
    assert_eq!(
        resolve_local_agent_shell(None).expect("default shell"),
        "pwsh.exe"
    );
    assert_eq!(
        resolve_local_agent_shell(Some("  ")).expect("blank shell"),
        "pwsh.exe"
    );
    let absolute_path = std::env::current_dir()
        .expect("current directory")
        .join("PowerShell 7")
        .join("pwsh.exe");
    let absolute = absolute_path
        .to_str()
        .expect("absolute path is valid UTF-8");
    assert_eq!(
        resolve_local_agent_shell(Some(absolute)).expect("absolute shell"),
        absolute
    );
    assert_eq!(
        resolve_local_agent_shell(Some("pwsh.exe"))
            .expect_err("relative shell")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        resolve_local_agent_shell(Some(r"relative\pwsh.exe"))
            .expect_err("relative shell")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
}

/// Agent-only default and explicit relative outputs must both anchor to the same absolute identity before creation; otherwise the child resolves config/stage
/// against its own cwd, writing trigger files elsewhere. Tests do not depend on Windows drive-letter literals.
///
/// @author kongweiguang
#[test]
fn agent_continuity_output_base_is_absolute_for_default_and_relative_request() {
    let current = std::env::current_dir().expect("current directory");
    let default = absolute_agent_continuity_output_base(None).expect("default output base");
    assert!(default.is_absolute());
    assert_eq!(
        default,
        current
            .join("target")
            .join("acceptance")
            .join("right-rail-agent-continuity")
    );

    let relative = Path::new("target")
        .join("acceptance")
        .join("relative agent run");
    let resolved =
        absolute_agent_continuity_output_base(Some(&relative)).expect("relative output base");
    assert!(resolved.is_absolute());
    assert_eq!(resolved, current.join(relative));
}

/// Long names may apply only to the isolated SFTP specialty, avoiding changing other acceptance input or user config.
///
/// @author kongweiguang
#[test]
fn long_fixture_names_require_sftp_submode() {
    let options =
        parse_options(["--long-fixture-host-names", "--sftp-functional-only"].map(OsString::from))
            .expect("long fixture names with SFTP mode");
    assert!(options.long_fixture_host_names);
    assert!(parse_options(["--long-fixture-host-names"].map(OsString::from)).is_err());
    assert!(
        parse_options(
            [
                "--sftp-functional-only",
                "--long-fixture-host-names",
                "--long-fixture-host-names"
            ]
            .map(OsString::from)
        )
        .is_err()
    );
}

/// Manifest arguments cannot repeat or fall back to relative paths, avoiding acceptance accidentally reading fixtures in another working directory.
///
/// @author kongweiguang
#[test]
fn fixture_manifest_requires_explicit_absolute_identity() {
    let absolute = std::env::temp_dir().join("acceptance-manifest.json");
    let options = parse_options([
        OsString::from("--fixture-manifest"),
        absolute.clone().into_os_string(),
    ])
    .expect("an explicit manifest is accepted");
    assert_eq!(options.fixture_manifest.as_ref(), Some(&absolute));
    assert!(
        parse_options([
            OsString::from("--fixture-manifest"),
            absolute.clone().into_os_string(),
            OsString::from("--fixture-manifest"),
            absolute.into_os_string(),
        ])
        .is_err()
    );
    assert!(read_fixture_manifest_from(Some(Path::new("relative-manifest.json"))).is_err());
}

/// The local file root must belong to the fixture containing the manifest, not another acceptance run or user directory.
///
/// @author kongweiguang
#[test]
fn fixture_local_files_belong_to_supplied_manifest_directory() {
    let fixture = tempfile::tempdir().expect("temporary fixture directory");
    let local = fixture.path().join("local-files");
    let unrelated = fixture.path().join("unrelated");
    fs::create_dir(&local).expect("fixture files directory");
    fs::create_dir(&unrelated).expect("unrelated directory");
    let manifest = fixture.path().join("manifest.json");
    assert_eq!(
        resolve_fixture_local_files_root(&manifest, &local).expect("fixture files root"),
        fs::canonicalize(&local).expect("canonical fixture files root")
    );
    assert!(resolve_fixture_local_files_root(&manifest, &unrelated).is_err());
}
