// @author kongweiguang

use super::*;
use std::{fs, path::PathBuf};

/// Takes an exclusive temp workspace with a random suffix, avoiding tests creating or deleting real repository files.
struct TemporaryPackageRoot(PathBuf);

impl TemporaryPackageRoot {
    /// Builds the isolated directory from the process id and high-resolution time, without modifying process-level environment variables.
    fn create() -> Self {
        let root = std::env::temp_dir().join(format!(
            "kerminal-package-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock is after Unix epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("create package config test root");
        Self(root)
    }
}

impl Drop for TemporaryPackageRoot {
    /// On test exit cleans only the unique temp root just created.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Static platform configs ship only 3 core binaries (kerminal / kerminal-plugin / kerminal-mcp) with the package, no standalone migration script.
///
/// @author kongweiguang
#[test]
fn platform_configs_exclude_legacy_migration_wrappers() {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate is under the workspace root");

    for config_name in [
        "Packager.windows.toml",
        "Packager.macos.toml",
        "Packager.linux.toml",
    ] {
        let config: toml::Value = toml::from_str(
            &fs::read_to_string(workspace.join("packaging").join(config_name))
                .expect("read platform package config"),
        )
        .expect("parse platform package config");
        let resources = config
            .get("resources")
            .and_then(toml::Value::as_array)
            .expect("platform resource list");

        assert!(
            !resources.iter().any(|resource| {
                resource
                    .get("src")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|src| src.contains("kerminal-migrate"))
            }),
            "{config_name} must not bundle removed kerminal-migrate wrappers"
        );
    }
}

/// Windows packaging pins the MSVC host target, avoiding inferring package format from the developer machine architecture.
#[test]
fn windows_target_selects_windows_configuration() {
    assert_eq!(
        command::packaging_config("x86_64-pc-windows-msvc").unwrap(),
        "Packager.windows.toml"
    );
}

/// Both supported macOS architectures share the app format config; architecture is decided by the explicit target.
#[test]
fn macos_targets_select_macos_configuration() {
    for target in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
        assert_eq!(
            command::packaging_config(target).unwrap(),
            "Packager.macos.toml"
        );
    }
}

/// A triple not in the delivery matrix must fail before launching cargo-packager.
#[test]
fn unsupported_targets_are_rejected() {
    assert!(command::packaging_config("x86_64-pc-windows-gnu").is_err());
}

/// Before packaging, the pinned release stdio MCP program must be built for the explicit target, never omitted or reused stale.
///
/// @author kongweiguang
#[test]
fn mcp_helper_build_uses_selected_locked_release_binary() {
    assert_eq!(
        command::mcp_helper_build_arguments("x86_64-pc-windows-msvc").unwrap(),
        vec![
            "--locked",
            "build",
            "--release",
            "--package",
            "kerminal-desktop",
            "--bin",
            "kerminal-mcp",
            "--target",
            "x86_64-pc-windows-msvc",
        ]
    );
    assert!(command::mcp_helper_build_arguments("unsupported-target").is_err());
}

/// package requires an explicit triple, preventing local host differences from silently changing the target format.
#[test]
fn package_requires_explicit_target_argument() {
    assert!(parse_package_target(&["package".into()]).is_err());
    assert_eq!(
        parse_package_target(&[
            "package".into(),
            "--target".into(),
            "x86_64-unknown-linux-gnu".into(),
        ])
        .unwrap(),
        "x86_64-unknown-linux-gnu"
    );
}

/// The local package command must pass the real target and workspace path to the candidate collection script.
#[test]
fn package_collector_receives_explicit_action_target_and_workspace() {
    let temporary_root = TemporaryPackageRoot::create();
    let root = &temporary_root.0;
    fs::create_dir_all(root.join("packaging")).expect("create packaging directory");
    fs::write(root.join("packaging/collect_candidates.py"), "# fixture")
        .expect("write collector fixture");
    let workspace = root.canonicalize().expect("canonical fixture root");

    let invocation = command::package_candidate_collector_command(
        &workspace,
        "x86_64-unknown-linux-gnu",
        "collect",
    )
    .expect("build package collector command");
    let arguments: Vec<String> = invocation
        .get_args()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();

    assert_eq!(invocation.get_program().to_string_lossy(), "python");
    assert_eq!(invocation.get_current_dir(), Some(workspace.as_path()));
    assert_eq!(
        arguments,
        vec![
            workspace
                .join("packaging/collect_candidates.py")
                .display()
                .to_string(),
            "collect".to_owned(),
            "--target".to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
            "--workspace".to_owned(),
            workspace.display().to_string(),
        ]
    );
}

/// Unknown actions or missing scripts fail before starting subprocesses, never misreporting a missed candidate collection as success.
#[test]
fn package_collector_rejects_missing_script_and_unknown_action() {
    let temporary_root = TemporaryPackageRoot::create();
    let root = temporary_root
        .0
        .canonicalize()
        .expect("canonical fixture root");

    assert!(
        command::package_candidate_collector_command(&root, "x86_64-pc-windows-msvc", "collect")
            .is_err()
    );
    assert!(
        command::package_candidate_collector_command(&root, "x86_64-pc-windows-msvc", "skip")
            .is_err()
    );
}

/// The packaging gate must reject a globally installed or otherwise unpinned cargo-about binary.
#[test]
fn cargo_about_version_is_pinned() {
    assert!(command::is_expected_cargo_about_version(
        "cargo-about 0.9.2\n"
    ));
    assert!(!command::is_expected_cargo_about_version(
        "cargo-about 0.9.1\n"
    ));
    assert!(!command::is_expected_cargo_about_version(
        "cargo-about 0.9.2 (custom)\n"
    ));
}

/// A successful process exit alone is insufficient; the generated package resource must be complete HTML.
#[test]
fn dependency_report_requires_license_sections() {
    let valid_report = "<!doctype html><title>Kerminal third-party dependency licenses</title><h2>Dependency notices and license texts</h2><section id=\"mit-0\">MIT</section>";
    assert!(command::validate_third_party_report(valid_report).is_ok());
    assert!(command::validate_third_party_report("<html></html>").is_err());
}

/// The Windows custom override install template and decoupled preflight section are enabled only for Windows targets and read no user data.
///
/// @author kongweiguang
#[test]
fn windows_installer_configuration_applies_only_to_windows_targets() {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let template = workspace.join("packaging/cargo-packager-nsis/installer.nsi");
    let section_file = workspace.join("packaging/stable-preinstall.nsi");
    let section = fs::read_to_string(&section_file).expect("read Windows preinstall section");
    let expected_template = template
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let mut windows: toml::map::Map<String, toml::Value> =
        toml::from_str("[nsis]\ninstallMode = 'currentUser'\n").unwrap();
    command::configure_windows_installer(&mut windows, "x86_64-pc-windows-msvc", &template)
        .unwrap();
    assert_eq!(
        windows["nsis"]["template"].as_str(),
        Some(expected_template.as_str())
    );
    assert_eq!(
        windows["nsis"]["preinstallSection"].as_str(),
        Some(section.as_str())
    );
    assert!(
        command::configure_windows_installer(&mut windows, "x86_64-pc-windows-msvc", &template)
            .is_err()
    );

    for target in [
        "x86_64-unknown-linux-gnu",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
    ] {
        let mut config = toml::map::Map::new();
        command::configure_windows_installer(&mut config, target, &template).unwrap();
        assert!(config.is_empty(), "{target} must not configure NSIS");
    }

    // The install section only waits for the main binary to exit, no longer running data preflight, parsing JSON or aborting on data anomalies.
    assert!(section.contains(r#"!insertmacro CheckMainAppRunning "preflight" 60"#));
    assert!(!section.contains("kerminal-migrate"));
    assert!(!section.contains("--installer-dry-run"));
    assert!(!section.contains("readiness"));
    assert!(!section.contains("recoveryPending"));
    assert!(!section.contains("CheckHelperAppsRunning"));
    assert!(!section.contains("Abort"));
    assert!(!section.contains("SetErrorLevel"));
    assert!(!section.contains("MessageBox"));
    assert!(!section.contains("powershell.exe"));
    // cargo-packager's unescape_newlines replaces $\n in preinstallSection with a real newline,
    // so $\n inside a single-line string literal makes makensis report an unterminated string.
    assert!(!section.contains("$\\n"));

    let template_text = fs::read_to_string(&template).unwrap();
    assert_eq!(
        template_text.matches(r#"!include "StrFunc.nsh""#).count(),
        1
    );
    assert_eq!(template_text.matches("Var PassiveMode").count(), 1);
    let passive_declaration = template_text
        .find("Var PassiveMode")
        .expect("PassiveMode declaration");
    for (reference, _) in template_text.match_indices("$PassiveMode") {
        assert!(
            passive_declaration < reference,
            "Var PassiveMode must be declared before the reference at byte {reference}"
        );
    }
    assert!(!template_text.contains("Page custom PageReinstall"));
    assert!(!template_text.contains("KillProcess"));
    assert!(template_text.contains("nsis_tauri_utils::SemverCompare $R0 \"0.0.0\""));
    assert!(template_text.contains("nsis_tauri_utils::SemverCompare \"${VERSION}\" $R0"));
    assert!(template_text.contains("EnsureProcessStopped \"${SCOPE}_mcp\" \"kerminal-mcp.exe\""));
    assert!(
        template_text.contains("EnsureProcessStopped \"${SCOPE}_plugin\" \"kerminal-plugin.exe\"")
    );
    assert!(template_text.contains("MB_RETRYCANCEL|MB_ICONEXCLAMATION"));
    // Every interactive failure MessageBox must respect both silent and passive (/P) modes.
    for (silent_jump, guarded_label) in [
        ("IfSilent early_checks_abort 0", "early_checks_abort"),
        (
            "IfSilent kerminal_abort_${LABEL_ID} 0",
            "kerminal_abort_${LABEL_ID}",
        ),
        ("IfSilent kerminal_main_abort 0", "kerminal_main_abort"),
        (
            "IfSilent kerminal_main_rename_abort 0",
            "kerminal_main_rename_abort",
        ),
        (
            "IfSilent kerminal_stage_abort_${LABEL_ID} 0",
            "kerminal_stage_abort_${LABEL_ID}",
        ),
        (
            "IfSilent reinst_uninstall_abort 0",
            "reinst_uninstall_abort",
        ),
    ] {
        assert!(template_text.contains(silent_jump), "missing {silent_jump}");
        let passive_guard =
            format!("${{IfThen}} $PassiveMode == 1 ${{|}} Goto {guarded_label} ${{|}}");
        assert!(
            template_text.contains(&passive_guard),
            "missing passive guard for {guarded_label}"
        );
    }

    let passive_option_reads = template_text
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| {
            pair[0] == "ClearErrors" && pair[1] == "${GetOptions} $CMDLINE \"/P\" $PassiveMode"
        })
        .count();
    assert_eq!(
        passive_option_reads, 2,
        "installer and uninstaller must clear stale errors immediately before reading /P"
    );

    let abort_invocation = "!insertmacro AbortCurrentOperation";
    let abort_macro_start = template_text
        .find("!macro AbortCurrentOperation")
        .expect("shared abort macro");
    let abort_macro_end = template_text[abort_macro_start..]
        .find("!macroend")
        .unwrap()
        + abort_macro_start;
    let abort_macro_body = &template_text[abort_macro_start..abort_macro_end];
    let instruction_position = |instruction: &str| {
        abort_macro_body
            .lines()
            .position(|line| line.trim() == instruction)
            .unwrap_or_else(|| panic!("missing {instruction} in AbortCurrentOperation"))
    };
    let set_error_level = instruction_position("SetErrorLevel 1");
    let passive_mode = instruction_position("${If} $PassiveMode == 1");
    let quit = instruction_position("Quit");
    let abort = instruction_position("Abort");
    assert!(
        set_error_level < passive_mode && passive_mode < quit && quit < abort,
        "AbortCurrentOperation must set the exit code, quit passive mode, then abort other modes"
    );
    assert!(
        template_text.matches(abort_invocation).count() >= 10,
        "all section abort sites must use AbortCurrentOperation"
    );
    // Notes in comments do not count; executable SetErrorLevel 1 may only remain in the shared macro.
    assert_eq!(
        template_text
            .lines()
            .filter(|line| line.trim() == "SetErrorLevel 1")
            .count(),
        1,
        "SetErrorLevel 1 must only be an executable instruction in AbortCurrentOperation"
    );

    let early_checks_start = template_text
        .find("Section EarlyChecks")
        .expect("early checks section");
    let early_checks_end = template_text[early_checks_start..]
        .find("SectionEnd")
        .unwrap()
        + early_checks_start;
    assert!(
        template_text[early_checks_start..early_checks_end].contains(abort_invocation),
        "EarlyChecks must use AbortCurrentOperation"
    );
    assert!(template_text.contains("!insertmacro CheckMainAppRunning \"install\" 10"));

    // Process exit determination must fail closed: continue only when FindProcess explicitly returns 1, not treating any non-zero as exited.
    let ensure_start = template_text
        .find("!macro EnsureProcessStopped ")
        .expect("process-stop macro");
    let ensure_end = template_text[ensure_start..].find("!macroend").unwrap() + ensure_start;
    let ensure_body = &template_text[ensure_start..ensure_end];
    assert_eq!(
        ensure_body.matches(abort_invocation).count(),
        2,
        "both EnsureProcessStopped failure paths must use AbortCurrentOperation"
    );
    assert!(ensure_body.contains("${If} $R0 == 1"));
    assert!(ensure_body.contains("${ElseIf} $R0 == 0"));
    assert!(!ensure_body.contains("${If} $R0 != 0"));

    for declaration in [
        "Var StagedMainOld",
        "Var StagedMcpOld",
        "Var StagedPluginOld",
    ] {
        assert_eq!(
            template_text.matches(declaration).count(),
            1,
            "missing or duplicate declaration: {declaration}"
        );
    }
    assert!(!template_text.contains("RollbackStagedHelper"));
    assert!(!template_text.contains("FinalizeStagedHelper"));

    // The main binary writes the probe then re-confirms the process; the != 1 failure branch is equivalent to allowing only == 1 (Absent) to continue.
    let stage_main_start = template_text
        .find("!macro StageMainBinary")
        .expect("main binary staging macro");
    let stage_main_end =
        template_text[stage_main_start..].find("!macroend").unwrap() + stage_main_start;
    let stage_main_body = &template_text[stage_main_start..stage_main_end];
    assert_eq!(
        stage_main_body.matches(abort_invocation).count(),
        2,
        "both StageMainBinary failure paths must use AbortCurrentOperation"
    );
    let probe = stage_main_body
        .find(r#"FileOpen $R1 "$INSTDIR\${MAINBINARYNAME}.exe" a"#)
        .expect("main binary write probe");
    let find_process = stage_main_body
        .find(r#"nsis_tauri_utils::FindProcess "${MAINBINARYNAME}.exe""#)
        .expect("main binary process re-check");
    assert!(
        probe < find_process,
        "the process state must be re-checked after the write probe"
    );
    assert!(
        stage_main_body[find_process..].contains("${If} $R0 != 1"),
        "main staging must abort unless FindProcess returns 1 (absent)"
    );
    assert!(!stage_main_body[find_process..].contains("${If} $R0 != 0"));
    assert!(stage_main_body.contains(
        r#"Rename "$INSTDIR\${MAINBINARYNAME}.exe" "$INSTDIR\.stale\${MAINBINARYNAME}.exe.$R2.old""#
    ));
    assert!(
        stage_main_body
            .contains(r#"StrCpy $StagedMainOld "$INSTDIR\.stale\${MAINBINARYNAME}.exe.$R2.old""#)
    );

    let stage_helper_start = template_text
        .find("!macro StageLockedHelperBinary ")
        .expect("helper binary staging macro");
    let stage_helper_end = template_text[stage_helper_start..]
        .find("!macroend")
        .unwrap()
        + stage_helper_start;
    let stage_helper_body = &template_text[stage_helper_start..stage_helper_end];
    assert_eq!(
        stage_helper_body.matches(abort_invocation).count(),
        1,
        "StageLockedHelperBinary must use AbortCurrentOperation"
    );

    let rollback_all_start = template_text
        .find("!macro RollbackStagedBinaries")
        .expect("collective rollback macro");
    let rollback_all_end = template_text[rollback_all_start..]
        .find("!macroend")
        .unwrap()
        + rollback_all_start;
    let rollback_all_body = &template_text[rollback_all_start..rollback_all_end];
    for invocation in [
        r#"!insertmacro RollbackStagedBinary $StagedMainOld "${MAINBINARYNAME}.exe""#,
        r#"!insertmacro RollbackStagedBinary $StagedMcpOld "kerminal-mcp.exe""#,
        r#"!insertmacro RollbackStagedBinary $StagedPluginOld "kerminal-plugin.exe""#,
    ] {
        assert!(
            rollback_all_body.contains(invocation),
            "missing {invocation}"
        );
    }

    let finalize_one_start = template_text
        .find("!macro FinalizeStagedBinary ")
        .expect("single staged binary finalization macro");
    let finalize_one_end = template_text[finalize_one_start..]
        .find("!macroend")
        .unwrap()
        + finalize_one_start;
    let finalize_one_body = &template_text[finalize_one_start..finalize_one_end];
    let immediate_delete = finalize_one_body
        .find(r#"Delete "${STAGED_PATH_VAR}""#)
        .expect("immediate staged-file delete");
    let reboot_delete = finalize_one_body
        .find(r#"Delete /REBOOTOK "${STAGED_PATH_VAR}""#)
        .expect("reboot staged-file delete");
    assert!(immediate_delete < reboot_delete);
    let clear_marker = finalize_one_body
        .find("StrCpy ${STAGED_PATH_VAR} \"\"")
        .expect("staged marker cleanup");
    assert!(reboot_delete < clear_marker);

    let finalize_all_start = template_text
        .find("!macro FinalizeStagedBinaries")
        .expect("collective finalization macro");
    let finalize_all_end = template_text[finalize_all_start..]
        .find("!macroend")
        .unwrap()
        + finalize_all_start;
    let finalize_all_body = &template_text[finalize_all_start..finalize_all_end];
    for variable in ["$StagedMainOld", "$StagedMcpOld", "$StagedPluginOld"] {
        let invocation = format!("!insertmacro FinalizeStagedBinary {variable}");
        assert!(
            finalize_all_body.contains(&invocation),
            "missing {invocation}"
        );
    }
    assert!(finalize_all_body.contains(r#"RMDir "$INSTDIR\.stale""#));

    assert!(template_text.contains(
        r#"!insertmacro StageLockedHelperBinary "mcp" "kerminal-mcp.exe" $StagedMcpOld"#
    ));
    assert!(template_text.contains(
        r#"!insertmacro StageLockedHelperBinary "plugin" "kerminal-plugin.exe" $StagedPluginOld"#
    ));

    // P0-8: the replacement binary is first written in try mode and checked; staged deletion commits only after all install artifacts complete.
    let install_start = template_text
        .find("Section Install")
        .expect("install section");
    let install_end = template_text[install_start..].find("SectionEnd").unwrap() + install_start;
    let install_body = &template_text[install_start..install_end];
    let cleanup = install_body
        .find("!insertmacro CleanupStaleBinaries")
        .expect("stale binary cleanup");
    let stage_main_call = install_body
        .find("!insertmacro StageMainBinary")
        .expect("main staging call");
    assert!(cleanup < stage_main_call);
    assert_eq!(
        install_body[cleanup..stage_main_call]
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        1,
        "StageMainBinary must immediately follow CleanupStaleBinaries"
    );

    let overwrite_try = install_body
        .find("SetOverwrite try")
        .expect("try overwrite mode");
    let main_extract = install_body
        .find(r#"File "${MAINBINARYSRCPATH}""#)
        .expect("main binary extraction");
    let helper_extract = install_body
        .find(r#"File /a "/oname={{this}}" "{{@key}}""#)
        .expect("helper binary extraction");
    let overwrite_on = install_body
        .find("SetOverwrite on")
        .expect("overwrite mode restore");
    assert!(overwrite_try < main_extract);
    assert!(main_extract < helper_extract);
    assert!(helper_extract < overwrite_on);
    assert!(
        install_body[main_extract..helper_extract]
            .matches("!insertmacro RollbackStagedBinaries")
            .count()
            >= 2,
        "both main extraction failure branches must roll back"
    );
    assert!(
        install_body[main_extract..helper_extract]
            .matches(abort_invocation)
            .count()
            >= 2,
        "both main extraction failure branches must use AbortCurrentOperation"
    );
    assert!(
        install_body[helper_extract..overwrite_on]
            .matches("!insertmacro RollbackStagedBinaries")
            .count()
            >= 2,
        "both helper extraction failure branches must roll back"
    );
    assert!(
        install_body[helper_extract..overwrite_on]
            .matches(abort_invocation)
            .count()
            >= 2,
        "both helper extraction failure branches must use AbortCurrentOperation"
    );

    let resources = install_body
        .find("{{#each resources}}")
        .expect("resource extraction");
    assert!(overwrite_on < resources);
    let finalize = install_body
        .find("!insertmacro FinalizeStagedBinaries")
        .expect("staged binary finalization");
    for (marker, description) in [
        ("{{#each resources}}", "resources"),
        ("{{#each file_associations", "file associations"),
        ("{{#each deep_link_protocols", "deep links"),
        ("WriteUninstaller ", "uninstaller"),
        (
            "WriteRegStr SHCTX \"${UNINSTKEY}\" \"DisplayName\"",
            "registry",
        ),
        ("shortcuts_done:", "shortcuts"),
    ] {
        let position = install_body
            .find(marker)
            .unwrap_or_else(|| panic!("missing {description}"));
        assert!(
            position < finalize,
            "{description} must be completed before staged binary finalization"
        );
    }
    let auto_close = install_body
        .find("SetAutoClose true")
        .expect("passive auto-close");
    assert!(
        finalize < auto_close,
        "finalization must stay near the section end"
    );

    assert!(template_text.matches("${If} ${Errors}").count() >= 2);
    assert!(template_text.contains(r#"${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe""#));
    assert!(template_text.contains(r#"${If} ${FileExists} "$INSTDIR\\{{this}}""#));
    let failed_start = template_text
        .find("Function .onInstFailed")
        .expect("install failure callback");
    let failed_end = template_text[failed_start..].find("FunctionEnd").unwrap() + failed_start;
    assert!(
        template_text[failed_start..failed_end].contains("!insertmacro RollbackStagedBinaries")
    );

    let rollback_start = template_text
        .find("!macro RollbackStagedBinary ")
        .expect("single staged binary rollback macro");
    let rollback_end = template_text[rollback_start..].find("!macroend").unwrap() + rollback_start;
    let rollback_body = &template_text[rollback_start..rollback_end];
    assert!(rollback_body.contains(r#"Rename "${STAGED_PATH_VAR}" "$INSTDIR\${FILENAME}""#));
    let delete_partial = rollback_body
        .find(r#"Delete "$INSTDIR\${FILENAME}""#)
        .expect("partial replacement cleanup");
    let restore_original = rollback_body
        .find(r#"Rename "${STAGED_PATH_VAR}""#)
        .expect("staged original restore");
    assert!(delete_partial < restore_original);

    // P1-6: passive uninstall must skip the confirmation page and not stop at a modal confirmation dialog.
    let confirm_page = template_text
        .find("!insertmacro MUI_UNPAGE_CONFIRM")
        .expect("uninstall confirmation page");
    let passive_pre = template_text
        .find("!define MUI_PAGE_CUSTOMFUNCTION_PRE un.SkipPageIfPassive")
        .expect("passive uninstall pre-page callback");
    assert!(passive_pre < confirm_page);
    let skip_start = template_text
        .find("Function un.SkipPageIfPassive")
        .expect("passive uninstall skip function");
    let skip_end = template_text[skip_start..].find("FunctionEnd").unwrap() + skip_start;
    let skip_body = &template_text[skip_start..skip_end];
    assert!(skip_body.contains("${If} $PassiveMode == 1"));
    assert!(skip_body.contains("Abort"));

    assert!(template_text.contains("!insertmacro CheckMainAppRunning \"uninstall\" 10"));
    assert!(template_text.contains("!insertmacro CheckHelperAppsRunning \"uninstall\""));
    let protocol_command = r#"$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""#;
    let registration = template_text
        .lines()
        .find(|line| line.contains("WriteRegStr SHCTX") && line.contains("shell\\open\\command"))
        .expect("协议注册命令存在");
    assert!(registration.ends_with(&format!("\"{protocol_command}\"")));
    assert!(template_text.contains(&format!("${{If}} $R7 == \"{protocol_command}\"")));
}

/// Verifies desktop and plugin programs for the same target come from the same release root, and any missing helper blocks packaging.
///
/// @author kongweiguang
#[test]
fn generated_packager_config_resolves_workspace_inputs_and_target_binary() {
    let temporary_root = TemporaryPackageRoot::create();
    let root = &temporary_root.0;
    fs::create_dir_all(root.join("packaging")).expect("create packaging config directory");
    fs::create_dir_all(root.join("packaging/cargo-packager-nsis"))
        .expect("create NSIS template fixture directory");
    fs::create_dir_all(root.join("resources")).expect("create resource directory");
    fs::write(
        root.join("packaging/cargo-packager-nsis/installer.nsi"),
        "; fixture NSIS template\n",
    )
    .expect("write NSIS template fixture");
    fs::create_dir_all(root.join("licenses")).expect("create licenses directory");
    fs::create_dir_all(root.join("target/package-output")).expect("create output directory");

    fs::write(
        root.join("Cargo.toml"),
        "[workspace.package]\nversion = \"0.4.0-dev.0\"\n",
    )
    .expect("write workspace version");
    fs::write(root.join("LICENSE"), "license").expect("write license fixture");
    fs::write(root.join("resources/icon.ico"), "icon").expect("write icon fixture");
    fs::write(root.join("THIRD_PARTY_NOTICES.md"), "notices").expect("write notices fixture");
    fs::write(
        root.join("licenses/THIRD_PARTY_DEPENDENCIES.html"),
        "<!doctype html>",
    )
    .expect("write dependency report fixture");
    fs::write(
        root.join("licenses/GPUI_KIT_LUCIDE_LICENSE.txt"),
        "Lucide license",
    )
    .expect("write Lucide license fixture");
    let external_target = TemporaryPackageRoot::create();
    let release_directory = external_target.0.join("x86_64-pc-windows-msvc/release");
    fs::create_dir_all(&release_directory).expect("create target release directory");
    fs::write(release_directory.join("kerminal.exe"), "executable")
        .expect("write built binary fixture");
    fs::write(
        release_directory.join("kerminal-plugin.exe"),
        "plugin helper",
    )
    .expect("write built plugin helper fixture");
    fs::write(
        release_directory.join("kerminal-mcp.exe"),
        "stdio mcp helper",
    )
    .expect("write built stdio mcp helper fixture");
    fs::write(
        root.join("packaging/Packager.windows.toml"),
        r#"
product-name = "Kerminal"
license-file = "../LICENSE"
icons = ["../resources/icon.ico"]
resources = [
  { src = "../THIRD_PARTY_NOTICES.md", target = "licenses/THIRD_PARTY_NOTICES.md" },
  { src = "../licenses/THIRD_PARTY_DEPENDENCIES.html", target = "licenses/THIRD_PARTY_DEPENDENCIES.html" },
  { src = "../licenses/GPUI_KIT_LUCIDE_LICENSE.txt", target = "licenses/GPUI_KIT_LUCIDE_LICENSE.txt" },
]

[[binaries]]
path = "kerminal"
main = true

[[binaries]]
path = "kerminal-plugin"
main = false

[[binaries]]
path = "kerminal-mcp"
main = false

[nsis]
installMode = "currentUser"

[[deep-link-protocols]]
schemes = ["kerminal"]
role = "viewer"
"#,
    )
    .expect("write platform config fixture");

    let prepared = command::prepare_packager_config_at(
        root,
        "x86_64-pc-windows-msvc",
        "Packager.windows.toml",
        &release_directory,
    )
    .expect("prepare absolute packager config");
    let generated: toml::Value =
        toml::from_str(&fs::read_to_string(&prepared.path).expect("read generated config"))
            .expect("parse generated config");
    let canonical_root = root.canonicalize().expect("canonical test root");
    let absolute = |relative: &str| {
        canonical_root
            .join(relative)
            .canonicalize()
            .expect("canonical fixture path")
            .to_string_lossy()
            .into_owned()
    };
    let expected_preinstall = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../packaging/stable-preinstall.nsi"),
    )
    .expect("read stable Windows preinstall section");
    let expected_nsis_template = absolute("packaging/cargo-packager-nsis/installer.nsi");
    let assert_windows_nsis = |config: &toml::Value, label: &str| {
        assert_eq!(
            config["nsis"]["template"].as_str(),
            Some(expected_nsis_template.as_str()),
            "{label} must use the custom Windows installer template"
        );
        assert_eq!(
            config["nsis"]["preinstallSection"].as_str(),
            Some(expected_preinstall.as_str()),
            "{label} must use the decoupled Windows preinstall section"
        );
    };

    assert_eq!(
        generated.get("version").and_then(toml::Value::as_str),
        Some("0.4.0-dev.0")
    );
    assert_windows_nsis(&generated, "prerelease dev");
    assert_eq!(
        generated.get("name").and_then(toml::Value::as_str),
        Some("kerminal-desktop")
    );
    assert_eq!(
        generated.get("out-dir").and_then(toml::Value::as_str),
        Some(absolute("target/package-output").as_str())
    );
    assert_eq!(
        generated.get("binaries-dir").and_then(toml::Value::as_str),
        Some(
            release_directory
                .canonicalize()
                .expect("canonical external release directory")
                .to_str()
                .expect("release directory is UTF-8")
        )
    );
    assert_eq!(
        generated.get("license-file").and_then(toml::Value::as_str),
        Some(absolute("LICENSE").as_str())
    );
    assert_eq!(
        generated
            .get("icons")
            .and_then(toml::Value::as_array)
            .and_then(|icons| icons.first())
            .and_then(toml::Value::as_str),
        Some(absolute("resources/icon.ico").as_str())
    );
    assert_eq!(
        generated
            .get("resources")
            .and_then(toml::Value::as_array)
            .and_then(|resources| resources.first())
            .and_then(|resource| resource.get("src"))
            .and_then(toml::Value::as_str),
        Some(absolute("THIRD_PARTY_NOTICES.md").as_str())
    );
    assert_eq!(
        generated
            .get("resources")
            .and_then(toml::Value::as_array)
            .and_then(|resources| resources.get(2))
            .and_then(|resource| resource.get("src"))
            .and_then(toml::Value::as_str),
        Some(absolute("licenses/GPUI_KIT_LUCIDE_LICENSE.txt").as_str())
    );
    assert_eq!(
        generated
            .get("resources")
            .and_then(toml::Value::as_array)
            .and_then(|resources| resources.get(2))
            .and_then(|resource| resource.get("target"))
            .and_then(toml::Value::as_str),
        Some("licenses/GPUI_KIT_LUCIDE_LICENSE.txt")
    );
    assert_eq!(
        generated
            .get("binaries")
            .and_then(toml::Value::as_array)
            .and_then(|binaries| binaries.first())
            .and_then(|binary| binary.get("path"))
            .and_then(toml::Value::as_str),
        Some("kerminal")
    );
    assert_eq!(
        generated
            .get("resources")
            .and_then(toml::Value::as_array)
            .map(Vec::len),
        Some(3),
        "only the 3 license resources should remain"
    );
    assert_eq!(
        generated
            .get("deep-link-protocols")
            .and_then(toml::Value::as_array)
            .and_then(|protocols| protocols.first())
            .and_then(|protocol| protocol.get("schemes"))
            .and_then(toml::Value::as_array)
            .and_then(|schemes| schemes.first())
            .and_then(toml::Value::as_str),
        Some("kerminal")
    );

    // Both stable and pre-release Windows targets must enable the custom template and decoupled preflight section.
    for (version, label) in [("0.4.22", "stable"), ("0.4.23-beta.1", "prerelease")] {
        fs::write(
            root.join("Cargo.toml"),
            format!("[workspace.package]\nversion = \"{version}\"\n"),
        )
        .expect("write workspace version fixture");
        let prepared_for_version = command::prepare_packager_config_at(
            root,
            "x86_64-pc-windows-msvc",
            "Packager.windows.toml",
            &release_directory,
        )
        .expect("prepare config for version fixture");
        let config_for_version: toml::Value = toml::from_str(
            &fs::read_to_string(&prepared_for_version.path).expect("read versioned config"),
        )
        .expect("parse versioned config");
        assert_eq!(
            config_for_version
                .get("version")
                .and_then(toml::Value::as_str),
            Some(version)
        );
        assert_windows_nsis(&config_for_version, label);
    }

    let generated_path = prepared.path.clone();
    drop(prepared);
    assert!(
        !generated_path.exists(),
        "temporary config is removed on drop"
    );

    fs::remove_file(release_directory.join("kerminal-plugin.exe"))
        .expect("remove plugin helper for fail-closed check");
    let missing_helper = command::prepare_packager_config_at(
        root,
        "x86_64-pc-windows-msvc",
        "Packager.windows.toml",
        &release_directory,
    );
    assert!(
        missing_helper.is_err(),
        "missing plugin helper must block packaging"
    );
    fs::write(
        release_directory.join("kerminal-plugin.exe"),
        "plugin helper",
    )
    .expect("restore plugin helper fixture");
    fs::remove_file(release_directory.join("kerminal-mcp.exe"))
        .expect("remove stdio mcp helper for fail-closed check");
    let missing_mcp = command::prepare_packager_config_at(
        root,
        "x86_64-pc-windows-msvc",
        "Packager.windows.toml",
        &release_directory,
    );
    assert!(
        missing_mcp.is_err(),
        "missing stdio mcp helper must block packaging"
    );
    fs::write(
        release_directory.join("kerminal-mcp.exe"),
        "stdio mcp helper",
    )
    .expect("restore stdio mcp helper fixture");
}

/// Retries only on transient volume lock and mount failures caused by hdiutil/create-dmg on macOS targets,
/// other platforms or real config/signing errors must surface immediately without retry.
///
/// @author kongweiguang
#[test]
fn macos_dmg_retry_predicate_only_matches_transient_hdiutil_failures() {
    let busy_log =
        "ERROR Error running create-dmg script\nstderr: hdiutil: create failed - Resource busy\n";
    assert!(command::is_transient_macos_dmg_failure(
        "x86_64-apple-darwin",
        busy_log
    ));
    assert!(command::is_transient_macos_dmg_failure(
        "aarch64-apple-darwin",
        "hdiutil: attach failed - Resource temporarily unavailable"
    ));
    assert!(command::is_transient_macos_dmg_failure(
        "x86_64-apple-darwin",
        "create-dmg: could not detach /Volumes/Kerminal"
    ));
    assert!(!command::is_transient_macos_dmg_failure(
        "x86_64-apple-darwin",
        "ERROR missing icon.icns while running cargo packager"
    ));
    assert!(!command::is_transient_macos_dmg_failure(
        "x86_64-unknown-linux-gnu",
        busy_log
    ));
    assert!(!command::is_transient_macos_dmg_failure(
        "x86_64-pc-windows-msvc",
        busy_log
    ));
}

/// Builds a minimal PE32+ file with the specified imported DLL name list, for deterministic CRT import guard verification.
///
/// @author kongweiguang
fn build_minimal_pe64_with_imports(dll_names: &[&str]) -> Vec<u8> {
    let pe_offset: usize = 0x80;
    let opt_size: usize = 240; // PE32+ standard optional header with 16 data directories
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
        // OriginalFirstThunk = 1 (non-zero), Name RVA, FirstThunk = 1
        section_data[desc_off..desc_off + 4].copy_from_slice(&1u32.to_le_bytes());
        section_data[desc_off + 12..desc_off + 16].copy_from_slice(&name_rva.to_le_bytes());
        section_data[desc_off + 16..desc_off + 20].copy_from_slice(&1u32.to_le_bytes());
    }

    let mut image = vec![0u8; raw_section_offset + section_data.len()];
    image[0..2].copy_from_slice(b"MZ");
    image[0x3c..0x40].copy_from_slice(&(pe_offset as u32).to_le_bytes());
    image[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");
    // NumberOfSections = 1
    image[pe_offset + 6..pe_offset + 8].copy_from_slice(&1u16.to_le_bytes());
    // SizeOfOptionalHeader = 240
    image[pe_offset + 20..pe_offset + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());

    let opt_off = pe_offset + 24;
    // PE32+ magic = 0x20b
    image[opt_off..opt_off + 2].copy_from_slice(&0x20bu16.to_le_bytes());
    // Import Directory (entry #1 at data_dir_offset + 8 = opt_off + 112 + 8)
    let imp_dir = opt_off + 120;
    image[imp_dir..imp_dir + 4].copy_from_slice(&section_va.to_le_bytes());
    image[imp_dir + 4..imp_dir + 8].copy_from_slice(&(descriptor_table_size as u32).to_le_bytes());

    // Section header (1 section)
    let sec = section_table_offset;
    image[sec..sec + 6].copy_from_slice(b".idata");
    let raw_size = section_data.len() as u32;
    image[sec + 8..sec + 12].copy_from_slice(&raw_size.to_le_bytes()); // VirtualSize
    image[sec + 12..sec + 16].copy_from_slice(&section_va.to_le_bytes()); // VirtualAddress
    image[sec + 16..sec + 20].copy_from_slice(&raw_size.to_le_bytes()); // SizeOfRawData
    image[sec + 20..sec + 24].copy_from_slice(&(raw_section_offset as u32).to_le_bytes()); // PointerToRawData

    image[raw_section_offset..].copy_from_slice(&section_data);
    image
}

/// Windows packaging must statically link the CRT: verify `.cargo/config.toml` enables `+crt-static`, and the PE guard precisely blocks dynamic VC++ runtime.
///
/// @author kongweiguang
#[test]
fn windows_packaging_requires_static_crt_and_rejects_dynamic_vcruntime_imports() {
    let cargo_config_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.cargo/config.toml");
    let cargo_config: toml::Value =
        toml::from_str(&fs::read_to_string(&cargo_config_path).expect("read .cargo/config.toml"))
            .expect("parse .cargo/config.toml");
    let win_flags = cargo_config["target"]["x86_64-pc-windows-msvc"]["rustflags"]
        .as_array()
        .expect("x86_64-pc-windows-msvc rustflags must be configured");
    assert!(
        win_flags
            .iter()
            .any(|flag| flag.as_str() == Some("target-feature=+crt-static")),
        "Windows x64 builds must enable +crt-static to avoid missing VCRUNTIME140.dll on clean machines"
    );

    let temporary_root = TemporaryPackageRoot::create();
    let clean_pe = temporary_root.0.join("clean.exe");
    fs::write(
        &clean_pe,
        build_minimal_pe64_with_imports(&["KERNEL32.dll", "ntdll.dll", "bcryptprimitives.dll"]),
    )
    .expect("write clean PE fixture");
    assert!(command::validate_windows_binary_crt_imports(&clean_pe).is_ok());

    let dynamic_pe = temporary_root.0.join("dynamic.exe");
    fs::write(
        &dynamic_pe,
        build_minimal_pe64_with_imports(&["KERNEL32.dll", "VCRUNTIME140.dll", "MSVCP140.dll"]),
    )
    .expect("write dynamic CRT PE fixture");
    let error = command::validate_windows_binary_crt_imports(&dynamic_pe)
        .expect_err("dynamic VC++ CRT imports must be rejected");
    let message = error.to_string();
    assert!(message.contains("VCRUNTIME140.dll"));
    assert!(message.contains("MSVCP140.dll"));
    assert!(message.contains("+crt-static"));

    let invalid_pe = temporary_root.0.join("invalid.exe");
    fs::write(&invalid_pe, b"not-a-pe").expect("write invalid PE fixture");
    assert!(command::validate_windows_binary_crt_imports(&invalid_pe).is_err());
}

/// All three executables in the Windows release directory must pass static CRT validation; any dynamic dependency must block packaging.
///
/// @author kongweiguang
#[test]
fn windows_release_crt_validation_covers_all_three_executables() {
    let temporary_root = TemporaryPackageRoot::create();
    let release_directory = temporary_root.0.join("release");
    fs::create_dir_all(&release_directory).expect("create Windows release fixture directory");
    let names = ["kerminal.exe", "kerminal-mcp.exe", "kerminal-plugin.exe"];
    let clean = build_minimal_pe64_with_imports(&["KERNEL32.dll", "ntdll.dll"]);
    let dynamic = build_minimal_pe64_with_imports(&["KERNEL32.dll", "VCRUNTIME140.dll"]);
    for name in names {
        fs::write(release_directory.join(name), &clean).expect("write clean release binary");
    }
    assert!(command::validate_windows_release_binaries_crt(&release_directory).is_ok());
    for name in names {
        fs::write(release_directory.join(name), &dynamic)
            .expect("write dynamic CRT release binary");
        let error = command::validate_windows_release_binaries_crt(&release_directory)
            .expect_err("dynamic CRT dependency in any release binary must be rejected");
        assert!(
            error.to_string().contains(name),
            "missing diagnostic for {name}: {error}"
        );
        fs::write(release_directory.join(name), &clean).expect("restore clean release binary");
    }
}
