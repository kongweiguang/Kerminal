//! Argument boundary tests for the offline config validation CLI, not touching the real user config root.
//!
//! @author kongweiguang

use std::{ffi::OsString, path::PathBuf};

use super::{parse_root_argument, run_from_args, run_validation};

/// Windows paths keep spaces in a single native argument, not re-joined or split by helpers.
///
/// @author kongweiguang
#[test]
fn validator_command_preserves_a_root_path_with_spaces() {
    let root = PathBuf::from(r"C:\Users\Name With Spaces\.kerminal-gpui");
    let parsed = parse_root_argument([
        OsString::from("--validate-config"),
        root.clone().into_os_string(),
    ]);

    assert_eq!(parsed, Some(Ok(root)));
}

/// Non-validator launch arguments must return to the main program's other early command handling.
///
/// @author kongweiguang
#[test]
fn validator_command_ignores_other_first_arguments() {
    let parsed = parse_root_argument([OsString::from("--right-rail-acceptance")]);

    assert_eq!(parsed, None);
}

/// Missing root, empty root, or extra arguments refuse execution, avoiding wrongly validating the current working directory.
///
/// @author kongweiguang
#[test]
fn validator_command_rejects_missing_empty_and_extra_arguments() {
    for arguments in [
        vec![OsString::from("--validate-config")],
        vec![OsString::from("--validate-config"), OsString::new()],
        vec![
            OsString::from("--validate-config"),
            OsString::from("config root"),
            OsString::from("unexpected"),
        ],
    ] {
        assert_eq!(parse_root_argument(arguments), Some(Err(())));
    }
}

/// CLI exit codes distinguish argument errors; missing root cannot be treated as normal startup or current-directory validation.
///
/// @author kongweiguang
#[test]
fn validator_command_returns_usage_error_for_missing_root() {
    let exit_code = run_from_args([OsString::from("--validate-config")]);

    assert_eq!(exit_code, Some(2));
}

/// The read-only CLI outputs a valid report and returns success for the default root without creating that root directory.
///
/// @author kongweiguang
#[test]
fn validator_command_returns_success_without_creating_a_missing_root() {
    let parent = tempfile::tempdir().expect("创建隔离父目录");
    let root = parent.path().join("root with spaces");
    let arguments = [
        OsString::from("--validate-config"),
        root.clone().into_os_string(),
    ];

    let exit_code = run_from_args(arguments);

    assert_eq!(exit_code, Some(0));
    assert!(!root.exists());
}

/// Config diagnostics output as valid JSON with a nonzero validation failure code and do not touch the original document.
///
/// @author kongweiguang
#[test]
fn validator_command_returns_invalid_status_without_rewriting_the_document() {
    let parent = tempfile::tempdir().expect("创建隔离父目录");
    let root = parent.path().join("invalid config");
    std::fs::create_dir(&root).expect("创建隔离配置根");
    let settings = root.join("settings.toml");
    let source = b"schema_version = 99\n";
    std::fs::write(&settings, source).expect("写入未来 schema 设置");
    let arguments = [OsString::from("--validate-config"), root.into_os_string()];

    let exit_code = run_from_args(arguments);

    assert_eq!(exit_code, Some(1));
    assert_eq!(std::fs::read(settings).unwrap(), source);
}

/// Samples first satisfy secret isolation rules, then verify the same plugin file uses codecs per catalog, avoiding other diagnostics masking the provider branch.
///
/// @author kongweiguang
#[test]
fn validator_uses_the_supplied_host_catalog() {
    use kerminal_application::connections::host_types::HostConfigurationType;
    use kerminal_infrastructure::configuration::host_configuration_catalog;

    let root = tempfile::tempdir().expect("隔离配置根");
    std::fs::write(root.path().join(".gitignore"), "secrets/vault-key.toml\n")
        .expect("验收配置保留密钥忽略规则");
    let hosts = root.path().join("hosts");
    std::fs::create_dir(&hosts).expect("创建主机目录");
    let path = hosts.join("validation-host.toml");
    let raw = "schema_version = 3\nid = \"validation-host\"\nprotocol = \"example-host\"\nprovider_id = \"example.plugin\"\nname = \"Validation\"\nsort_order = 0\nconfiguration_version = 1\ncreated_at = \"2026-01-01T00:00:00Z\"\nupdated_at = \"2026-01-01T00:00:00Z\"\n\n[configuration]\naddress = \"\"\n";
    std::fs::write(&path, raw).expect("写入插件主机");
    let unknown = host_configuration_catalog(Vec::new()).expect("内置目录");
    let codec = unknown
        .get("kerminal", "ssh")
        .expect("内置 codec")
        .codec
        .clone();
    let extension =
        HostConfigurationType::new("example.plugin", "example-host", codec).expect("扩展类型");
    let known = host_configuration_catalog(vec![extension]).expect("扩展目录");

    assert_eq!(run_validation(root.path(), &known), 1);
    assert_eq!(run_validation(root.path(), &unknown), 0);
    assert_eq!(std::fs::read_to_string(path).expect("原文未改写"), raw);
}
