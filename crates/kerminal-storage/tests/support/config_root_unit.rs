//! Isolated tests for user data directory selection rules, not reading host user config.
//!
//! @author kongweiguang

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};
#[cfg(windows)]
use std::{os::windows::process::CommandExt, process::Command};

use super::{
    ConfigRootError, points_to_formal_default_from_inputs, points_to_named_default,
    resolve_from_inputs,
};

/// Cover explicit root source decisions with isolated temp paths, without reading or modifying real user config.
///
/// @author kongweiguang
#[test]
fn formal_root_check_resolves_relative_dot_segments() {
    #[cfg(windows)]
    let (home, current, relative, isolated) = (
        r"C:\owned-test-home",
        r"C:\owned-test-home\work",
        r"..\.kerminal\.",
        r"C:\owned-test-home\target\isolated-879fe9f8-config",
    );
    #[cfg(not(windows))]
    let (home, current, relative, isolated) = (
        "/owned-test-home",
        "/owned-test-home/work",
        "../.kerminal/.",
        "/owned-test-home/target/isolated-879fe9f8-config",
    );
    assert!(points_to_formal_default_from_inputs(
        Path::new(relative),
        Some(PathBuf::from(home)),
        Some(PathBuf::from(current)),
    ));
    assert!(!points_to_formal_default_from_inputs(
        Path::new(isolated),
        Some(PathBuf::from(home)),
        Some(PathBuf::from(current)),
    ));
}

/// Windows covers path alias scenarios where ordinary users lack symlink privilege via directory junctions; Unix uses native directory links.
///
/// @author kongweiguang
fn create_directory_alias(link: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; try { New-Item -ItemType Junction -Path $env:KERMINAL_TEST_ALIAS -Target $env:KERMINAL_TEST_SOURCE | Out-Null; exit 0 } catch { [Console]::Error.WriteLine($_.ToString()); exit 1 }";
        let run = |shell: &str| {
            let mut command = Command::new(shell);
            command
                .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
                .env("KERMINAL_TEST_ALIAS", link)
                .env("KERMINAL_TEST_SOURCE", target)
                .creation_flags(CREATE_NO_WINDOW);
            command.output()
        };
        let output = match run("pwsh") {
            Err(error) if error.kind() == io::ErrorKind::NotFound => run("powershell.exe")?,
            Err(error) => return Err(error),
            Ok(output) => output,
        };
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "PowerShell failed to create isolated directory junction: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )))
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
}

/// When an existing data root is reached via a parent directory link, offline checks must still recognize its formal directory identity.
///
/// @author kongweiguang
#[test]
fn formal_root_check_resolves_existing_directory_alias() {
    let fixture = tempfile::tempdir().expect("isolated root identity fixture");
    let home = fixture.path().join("user home");
    let formal_root = home.join(".kerminal");
    fs::create_dir_all(&formal_root).expect("isolated formal root");
    let alias = fixture.path().join("home alias");
    create_directory_alias(&alias, &home).expect("create isolated directory junction");

    assert!(points_to_formal_default_from_inputs(
        &alias.join(".kerminal"),
        Some(home),
        Some(fixture.path().to_path_buf()),
    ));
}

/// `..` after a symlink resolves against the link target; comparison must keep the order the filesystem actually processes paths.
///
/// @author kongweiguang
#[test]
fn formal_root_check_resolves_parent_segments_after_directory_alias() {
    let fixture = tempfile::tempdir().expect("isolated root identity fixture");
    let home = fixture.path().join("real home");
    let linked_child = home.join("child");
    let formal_root = home.join(".kerminal");
    fs::create_dir_all(&linked_child).expect("isolated linked child");
    fs::create_dir_all(&formal_root).expect("isolated formal root");
    let alias = fixture.path().join("home child alias");
    create_directory_alias(&alias, &linked_child).expect("create isolated directory junction");

    let aliased_root = alias.join("..").join(".kerminal");
    assert!(points_to_formal_default_from_inputs(
        &aliased_root,
        Some(home),
        Some(fixture.path().to_path_buf()),
    ));
}

/// After missing components are cancelled by `..`, subsequent links resolve again, preventing lexical suffixes masking formal directory aliases.
///
/// @author kongweiguang
#[test]
fn formal_root_check_resolves_alias_after_cancelled_missing_component() {
    let fixture = tempfile::tempdir().expect("isolated root identity fixture");
    let home = fixture.path().join("real home");
    let formal_root = home.join(".kerminal");
    fs::create_dir_all(&formal_root).expect("isolated formal root");
    let alias = fixture.path().join("home child alias");
    create_directory_alias(&alias, &home).expect("create isolated directory junction");
    let root_after_cancelled_missing = fixture
        .path()
        .join("missing component")
        .join("..")
        .join("home child alias")
        .join(".kerminal");

    assert!(points_to_formal_default_from_inputs(
        &root_after_cancelled_missing,
        Some(home),
        Some(fixture.path().to_path_buf()),
    ));
}

/// Even before the formal root is created, resolve existing parent links, and identity probing must not create directories just to compare paths.
///
/// @author kongweiguang
#[test]
fn missing_formal_root_resolves_parent_alias_without_creating_root() {
    let fixture = tempfile::tempdir().expect("isolated root identity fixture");
    let home = fixture.path().join("user home");
    fs::create_dir_all(&home).expect("isolated home directory");
    let formal_root = home.join(".kerminal");
    let alias = fixture.path().join("home alias");
    create_directory_alias(&alias, &home).expect("create isolated directory junction");
    let aliased_root = alias.join(".kerminal");

    assert!(!formal_root.exists());
    assert!(points_to_formal_default_from_inputs(
        &aliased_root,
        Some(home),
        Some(fixture.path().to_path_buf()),
    ));
    assert!(!formal_root.exists());
}

/// When root identity is unknown, offline checks cannot be disabled, avoiding treating missing home/cwd as proven isolation.
///
/// @author kongweiguang
#[test]
fn uncertain_root_origin_conservatively_requires_legacy_instance_check() {
    assert!(points_to_formal_default_from_inputs(
        Path::new("relative"),
        None,
        None
    ));
    assert!(points_to_formal_default_from_inputs(
        Path::new("relative"),
        Some(PathBuf::from("relative-home")),
        None,
    ));
    #[cfg(windows)]
    assert!(points_to_formal_default_from_inputs(
        Path::new("C:\\isolated\0root"),
        Some(PathBuf::from(r"C:\unavailable-user-home")),
        None,
    ));
    #[cfg(not(windows))]
    assert!(points_to_formal_default_from_inputs(
        Path::new("/isolated\0root"),
        Some(PathBuf::from("/unavailable-user-home")),
        None,
    ));
}

/// Windows uses the same drive and UNC lexical identity; case/prefix aliases cannot make an explicit formal root bypass legacy instance checks.
///
/// @author kongweiguang
#[cfg(windows)]
#[test]
fn windows_formal_root_check_accepts_ascii_case_and_extended_prefixes() {
    for root in [
        r"c:/owned-test-home/.Kerminal",
        r"\\?\C:\owned-test-home\.kerminal",
        r"C:\owned-test-home\nested\..\.kerminal",
    ] {
        assert!(points_to_formal_default_from_inputs(
            Path::new(root),
            Some(PathBuf::from(r"C:\owned-test-home")),
            None,
        ));
    }
    assert!(points_to_formal_default_from_inputs(
        Path::new(r"\\?\UNC\server\share\owned\.kerminal"),
        Some(PathBuf::from(r"\\server\share\owned")),
        None,
    ));
    assert!(
        points_to_formal_default_from_inputs(
            Path::new(r"C:\Usér\.kerminal"),
            Some(PathBuf::from(r"C:\USÉR")),
            None,
        ),
        "Unicode case ambiguity must enable, not bypass, the old-instance guard"
    );
    assert!(
        points_to_formal_default_from_inputs(
            Path::new(r"\\.\C:\owned-test-home\.kerminal"),
            Some(PathBuf::from(r"C:\owned-test-home")),
            None,
        ),
        "unrecognized device path identity must not bypass the old-instance guard"
    );
    assert!(
        !points_to_formal_default_from_inputs(
            Path::new(r"C:\含中文的home\isolated-879fe9f8-config"),
            Some(PathBuf::from(r"C:\含中文的home")),
            None,
        ),
        "known isolated UUID root must not probe the real legacy instance"
    );
}

/// Different case on Unix is always a different lexical path, unaffected by Windows offline protection policy.
///
/// @author kongweiguang
#[cfg(not(windows))]
#[test]
fn unix_formal_root_check_preserves_case_sensitive_identity() {
    assert!(!points_to_formal_default_from_inputs(
        Path::new("/owned-home/.Kerminal"),
        Some(PathBuf::from("/owned-home")),
        None,
    ));
    assert!(points_to_formal_default_from_inputs(
        Path::new("/owned-home/.kerminal"),
        Some(PathBuf::from("/owned-home")),
        None,
    ));
}

/// Unix treats drive letters and backslashes as ordinary file names; Windows prefix rules cannot be applied and misjudge config root identity.
///
/// @author kongweiguang
#[cfg(unix)]
#[test]
fn unix_formal_root_check_preserves_windows_looking_directory_names() {
    let fixture = tempfile::tempdir().expect("isolated Unix root identity fixture");
    let home = fixture.path().join(r"C:\owned-home");
    let formal_root = home.join(".kerminal");
    fs::create_dir_all(&formal_root).expect("isolated Unix formal root");

    assert!(points_to_formal_default_from_inputs(
        &formal_root,
        Some(home),
        Some(fixture.path().to_path_buf()),
    ));
    assert!(!points_to_formal_default_from_inputs(
        &fixture.path().join("C:").join("owned-home/.kerminal"),
        Some(fixture.path().join(r"C:\owned-home")),
        Some(fixture.path().to_path_buf()),
    ));
}

/// Explicit env var override has highest priority, easing isolated dev and install testing of real user data.
///
/// @author kongweiguang
#[test]
fn explicit_root_is_used_without_normalizing_it() {
    let result = resolve_from_inputs(
        Some(OsString::from("sandbox/config")),
        Some(PathBuf::from("home")),
        true,
    );

    assert_eq!(
        result.expect("explicit path is valid"),
        PathBuf::from("sandbox/config")
    );
}

/// An explicitly empty path is likely a deployment config error; block startup instead of silently falling back to home.
///
/// @author kongweiguang
#[test]
fn empty_override_is_rejected() {
    let result = resolve_from_inputs(Some(OsString::new()), Some(PathBuf::from("home")), true);

    assert!(matches!(result, Err(ConfigRootError::EmptyOverride)));
}

/// Both release paths must match legacy root identity checks, avoiding missed migration for formal packages or accidental migration for dev packages.
///
/// @author kongweiguang
#[test]
fn defaults_separate_stable_and_development_data() {
    let fixture = tempfile::tempdir().expect("隔离用户 home");
    let home = fixture.path().to_path_buf();
    for (formal_build, directory) in [(true, ".kerminal"), (false, ".kerminal-gpui")] {
        let root = resolve_from_inputs(None, Some(home.clone()), formal_build).unwrap();
        assert_eq!(root, home.join(directory));
        assert_eq!(
            points_to_formal_default_from_inputs(&root, Some(home.clone()), None),
            formal_build
        );
        assert!(!root.exists());
    }
}

/// Backup policy's strict default-root comparison also resolves only existing prefixes; missing roots are not created, and unknown identity conservatively rejects.
///
/// @author kongweiguang
#[test]
fn strict_default_root_identity_is_read_only_and_conservative() {
    let fixture = tempfile::tempdir().expect("isolated strict identity fixture");
    let home = fixture.path().join("home");
    fs::create_dir(&home).expect("isolated home");
    let root = home.join(".kerminal-gpui");
    assert!(points_to_named_default(
        &root,
        Some(home.clone()),
        Some(fixture.path()),
        ".kerminal-gpui",
    ));
    assert!(!root.exists());
    assert!(!points_to_named_default(
        Path::new("relative"),
        None,
        None,
        ".kerminal-gpui",
    ));
}

/// Refuse default startup when home is unavailable, but explicit isolated roots still work, avoiding silently writing to another account's directory.
///
/// @author kongweiguang
#[test]
fn missing_home_requires_explicit_root() {
    let path = resolve_from_inputs(Some(OsString::from("sandbox/config")), None, true);
    let missing_home = resolve_from_inputs(None, None, true);

    assert_eq!(
        path.expect("explicit root does not need a home"),
        PathBuf::from("sandbox/config")
    );
    assert!(matches!(
        missing_home,
        Err(ConfigRootError::HomeDirectoryUnavailable)
    ));
}
