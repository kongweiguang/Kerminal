//! Configuring startup recovery scanning and read-only schema diagnosis is necessary. Storage locks and atomic commits are still managed by the facade.
//!
//! @author kongweiguang

use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::connections::management::{
    AuthenticationFieldError, AuthenticationFieldPresence,
    validate_authentication_fields_for_protocol_name,
};
use kerminal_application::AppResult;
use kerminal_application::connections::host_types::{HostConfigurationCatalog, valid_host_type_id};
use kerminal_application::connections::management::{
    RdpDisplayOptions, RdpSharedFolder, host_note_is_valid, is_reserved_serial_host_tag,
    validate_local_environment_reference,
};
use kerminal_application::preferences::{
    ConfigurationValidationDiagnostic, ConfigurationValidationReport, ConfigurationValidationScope,
    ConfigurationValidationSeverity,
};
use kerminal_domain::{
    connections::{CredentialRef, is_valid_private_key_path_str},
    identity::HostId,
    preferences::{
        ConfigDocumentPath, ConfigurationIssue, ConfigurationIssueKind, ConfigurationMode,
        ConfigurationRecoveryState,
    },
};

use super::{read_configuration_file, safe_relative_path, unreadable_issue};

const SETTINGS_SCHEMA_VERSION: i64 = 1;
const HOST_SCHEMA_VERSION: i64 = 3;

/// Check the host type based on the directories frozen during startup. Ensure that the decoder rules used by the watcher are the same as those used in the initial scan.
pub(super) fn inspect_startup_configuration_with_host_types(
    root: &Path,
    host_types: &HostConfigurationCatalog,
) -> ConfigurationRecoveryState {
    inspect_startup_configuration_inner(root, Some(host_types))
}

/// All directories are scanned once for security purposes. If a directory is not provided, the scan will still be performed, but only using old migration methods that do not rely on plugins.
fn inspect_startup_configuration_inner(
    root: &Path,
    host_types: Option<&HostConfigurationCatalog>,
) -> ConfigurationRecoveryState {
    let mut issues = Vec::new();
    inspect_startup_file(
        root,
        Path::new("settings.toml"),
        ConfigDocumentPath::Settings,
        &mut issues,
        host_types,
    );

    inspect_startup_file(
        root,
        Path::new("hosts/groups.toml"),
        ConfigDocumentPath::HostGroups,
        &mut issues,
        host_types,
    );
    inspect_startup_directory(
        root,
        "profiles",
        ConfigDirectoryKind::Profiles,
        &mut issues,
        host_types,
    );
    inspect_startup_directory(
        root,
        "hosts",
        ConfigDirectoryKind::Hosts,
        &mut issues,
        host_types,
    );
    inspect_startup_directory(
        root,
        "snippets",
        ConfigDirectoryKind::Snippets,
        &mut issues,
        host_types,
    );
    inspect_startup_directory(
        root,
        "workflows",
        ConfigDirectoryKind::Workflows,
        &mut issues,
        host_types,
    );
    issues.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));

    let mode = if issues.is_empty() {
        ConfigurationMode::ReadWrite
    } else {
        ConfigurationMode::ReadOnlyRecovery
    };
    ConfigurationRecoveryState { mode, issues }
}

/// Directory scanning only lists those `.toml` documents that are known to exist. Directories and entries with symbolic links still follow the old semantics for reading data, but any invalid links will be reported as such.
fn inspect_startup_directory(
    root: &Path,
    relative_directory: &str,
    kind: ConfigDirectoryKind,
    issues: &mut Vec<ConfigurationIssue>,
    host_types: Option<&HostConfigurationCatalog>,
) {
    let directory = root.join(relative_directory);
    let entry_metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            issues.push(unreadable_issue(relative_directory.to_owned()));
            return;
        }
    };
    let metadata = if entry_metadata.file_type().is_symlink() {
        match fs::metadata(&directory) {
            Ok(metadata) => metadata,
            Err(_) => {
                issues.push(unreadable_issue(relative_directory.to_owned()));
                return;
            }
        }
    } else {
        entry_metadata
    };
    if !metadata.is_dir() {
        issues.push(unreadable_issue(relative_directory.to_owned()));
        return;
    }

    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(_) => {
            issues.push(unreadable_issue(relative_directory.to_owned()));
            return;
        }
    };
    let mut entries = entries.collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.as_ref().map(|entry| entry.file_name()).ok());
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                issues.push(unreadable_issue(relative_directory.to_owned()));
                continue;
            }
        };
        let path = entry.path();
        if path.extension() != Some(OsStr::new("toml")) {
            continue;
        }
        if kind == ConfigDirectoryKind::Hosts && entry.file_name() == OsStr::new("groups.toml") {
            continue;
        }

        let relative = PathBuf::from(relative_directory).join(entry.file_name());
        let display_path = safe_relative_path(&relative);
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                issues.push(unreadable_issue(display_path));
                continue;
            }
        };
        if !file_type.is_file() && !file_type.is_symlink() {
            issues.push(unreadable_issue(display_path));
            continue;
        }
        let Some(id) = path.file_stem().and_then(OsStr::to_str) else {
            issues.push(unreadable_issue(display_path));
            continue;
        };
        inspect_startup_file(root, &relative, kind.document_path(id), issues, host_types);
    }
}

/// Select the disk schema based on the directory structure. The groups.toml file is checked using a fixed path, so it won’t be mistakenly interpreted as a host ID.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigDirectoryKind {
    Profiles,
    Hosts,
    Snippets,
    Workflows,
}

impl ConfigDirectoryKind {
    /// Map the files that have been enumerated and have path constraints to business document types.
    fn document_path(self, id: &str) -> ConfigDocumentPath {
        match self {
            Self::Profiles => ConfigDocumentPath::Profile(id.to_owned()),
            Self::Hosts => ConfigDocumentPath::Host(id.to_owned()),
            Self::Snippets => ConfigDocumentPath::Snippet(id.to_owned()),
            Self::Workflows => ConfigDocumentPath::Workflow(id.to_owned()),
        }
    }
}

/// The coordinates of the security file for the read-only validator; the absolute path never leads to any diagnostic results.
struct ValidationFile {
    path: ConfigDocumentPath,
    relative: PathBuf,
    label: String,
}

/// Based on the business scope, the current schema validator is reused for scanning the configuration tree. Additionally, functionality for cross-file correlation checking is also incorporated into this process.
///
/// @author kongweiguang
pub(super) fn validate_configuration_root(
    root: &Path,
    requested: ConfigurationValidationScope,
    host_types: &HostConfigurationCatalog,
) -> AppResult<ConfigurationValidationReport> {
    let mut report = ConfigurationValidationReport::new(requested);
    let needs_groups = requested.includes(ConfigurationValidationScope::Profiles)
        || requested.includes(ConfigurationValidationScope::Hosts);
    let groups_value = needs_groups.then(|| {
        read_validation_document(
            root,
            ConfigDocumentPath::HostGroups,
            Path::new("hosts/groups.toml"),
            ConfigurationValidationScope::Hosts,
            &mut report,
            host_types,
        )
    });
    let group_entries = groups_value
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(|value| value.get("groups"))
        .and_then(toml::Value::as_array);
    let mut group_ids = std::collections::BTreeSet::new();
    if let Some(entries) = group_entries {
        for entry in entries {
            if let Some(id) = entry.get("id").and_then(toml::Value::as_str) {
                group_ids.insert(id.to_owned());
            }
        }
    }

    if requested.includes(ConfigurationValidationScope::Settings) {
        let settings = read_validation_document(
            root,
            ConfigDocumentPath::Settings,
            Path::new("settings.toml"),
            ConfigurationValidationScope::Settings,
            &mut report,
            host_types,
        );
        report.record_checked(
            ConfigurationValidationScope::Settings,
            "settings.toml",
            if settings.is_some() {
                "settings loaded"
            } else {
                "settings defaults active"
            },
        );
    }

    if requested.includes(ConfigurationValidationScope::Profiles) {
        let files = validation_directory_files(
            root,
            "profiles",
            ConfigDirectoryKind::Profiles,
            &mut report,
        );
        let mut loaded = 0usize;
        for file in files {
            let Some(value) = read_validation_document(
                root,
                file.path,
                &file.relative,
                ConfigurationValidationScope::Profiles,
                &mut report,
                host_types,
            ) else {
                continue;
            };
            loaded += 1;
            if value
                .get("sidebar_group_id")
                .and_then(toml::Value::as_str)
                .is_some_and(|group_id| !group_ids.contains(group_id))
            {
                report.record(ConfigurationValidationDiagnostic {
                    severity: ConfigurationValidationSeverity::Error,
                    scope: ConfigurationValidationScope::Profiles,
                    path: file.label,
                    message: "sidebar_group_id does not reference hosts/groups.toml".into(),
                    line: None,
                    column: None,
                    key: Some("sidebar_group_id".to_owned()),
                    recovery: Some(
                        "Add the group to hosts/groups.toml or clear sidebar_group_id.".to_owned(),
                    ),
                });
            }
        }
        report.record_checked(
            ConfigurationValidationScope::Profiles,
            "profiles/*.toml",
            format!("{loaded} profile(s) loaded"),
        );
    }

    if requested.includes(ConfigurationValidationScope::Hosts) {
        let raw_group_count = group_entries.map_or(0, |entries| entries.len());
        report.record_checked(
            ConfigurationValidationScope::Hosts,
            "hosts/groups.toml",
            format!("{raw_group_count} group(s) loaded"),
        );
        if let Some(entries) = group_entries {
            let mut seen = std::collections::BTreeSet::new();
            for entry in entries {
                let Some(id) = entry.get("id").and_then(toml::Value::as_str) else {
                    continue;
                };
                if !seen.insert(id) {
                    report.record(ConfigurationValidationDiagnostic {
                        severity: ConfigurationValidationSeverity::Error,
                        scope: ConfigurationValidationScope::Hosts,
                        path: "hosts/groups.toml".into(),
                        message: "duplicate group id".into(),
                        line: None,
                        column: None,
                        key: Some("id".to_owned()),
                        recovery: Some("Keep each hosts/groups.toml group id unique.".to_owned()),
                    });
                }
            }
        }
        let files =
            validation_directory_files(root, "hosts", ConfigDirectoryKind::Hosts, &mut report);
        let mut loaded = 0usize;
        for file in files {
            let Some(value) = read_validation_document(
                root,
                file.path,
                &file.relative,
                ConfigurationValidationScope::Hosts,
                &mut report,
                host_types,
            ) else {
                continue;
            };
            loaded += 1;
            if let (Some(provider_id), Some(type_id)) = (
                value.get("provider_id").and_then(toml::Value::as_str),
                value.get("protocol").and_then(toml::Value::as_str),
            ) && host_types.get(provider_id, type_id).is_none()
            {
                report.record(ConfigurationValidationDiagnostic {
                    severity: ConfigurationValidationSeverity::Warning,
                    scope: ConfigurationValidationScope::Hosts,
                    path: file.label.clone(),
                    message: "主机提供方不可用，原始配置已保留".into(),
                    line: None,
                    column: None,
                    key: Some("provider_id".into()),
                    recovery: Some("启用对应提供方后重新加载配置。".into()),
                });
            }
            if value
                .get("group_id")
                .and_then(toml::Value::as_str)
                .is_some_and(|group_id| !group_ids.contains(group_id))
            {
                report.record(ConfigurationValidationDiagnostic {
                    severity: ConfigurationValidationSeverity::Error,
                    scope: ConfigurationValidationScope::Hosts,
                    path: file.label,
                    message: "group_id does not reference hosts/groups.toml".into(),
                    line: None,
                    column: None,
                    key: Some("group_id".to_owned()),
                    recovery: Some(
                        "Add the group to hosts/groups.toml or clear group_id.".to_owned(),
                    ),
                });
            }
        }
        report.record_checked(
            ConfigurationValidationScope::Hosts,
            "hosts/*.toml",
            format!("{loaded} public host file(s) loaded"),
        );
    }

    if requested.includes(ConfigurationValidationScope::Snippets) {
        let files = validation_directory_files(
            root,
            "snippets",
            ConfigDirectoryKind::Snippets,
            &mut report,
        );
        let mut loaded = 0usize;
        for file in files {
            if read_validation_document(
                root,
                file.path,
                &file.relative,
                ConfigurationValidationScope::Snippets,
                &mut report,
                host_types,
            )
            .is_some()
            {
                loaded += 1;
            }
        }
        report.record_checked(
            ConfigurationValidationScope::Snippets,
            "snippets/*.toml",
            format!("{loaded} snippet(s) loaded"),
        );
    }

    if requested.includes(ConfigurationValidationScope::Workflows) {
        let files = validation_directory_files(
            root,
            "workflows",
            ConfigDirectoryKind::Workflows,
            &mut report,
        );
        let mut loaded = 0usize;
        for file in files {
            let label = file.label.clone();
            let Some(value) = read_validation_document(
                root,
                file.path,
                &file.relative,
                ConfigurationValidationScope::Workflows,
                &mut report,
                host_types,
            ) else {
                continue;
            };
            loaded += 1;
            validate_workflow_sequence(&value, &label, &mut report);
        }
        report.record_checked(
            ConfigurationValidationScope::Workflows,
            "workflows/*.toml",
            format!("{loaded} workflow(s) loaded"),
        );
    }

    if requested.includes(ConfigurationValidationScope::Profiles)
        && root
            .join(super::profile_default_transaction::profile_default_journal_path())
            .exists()
    {
        report.record(ConfigurationValidationDiagnostic {
            severity: ConfigurationValidationSeverity::Error,
            scope: ConfigurationValidationScope::Profiles,
            path: ".storage-transactions/profile-default.json".into(),
            message: "default profile transaction needs recovery".into(),
            line: None,
            column: None,
            key: None,
            recovery: Some(
                "Restart the application to recover the pending profile transaction.".to_owned(),
            ),
        });
    }
    Ok(report)
}

/// Read a single security enumeration configuration file and verify it using the current schema validator. If there are any failures, only masking-related diagnostics will be displayed.
///
/// @author kongweiguang
fn read_validation_document(
    root: &Path,
    document_path: ConfigDocumentPath,
    relative: &Path,
    scope: ConfigurationValidationScope,
    report: &mut ConfigurationValidationReport,
    host_types: &HostConfigurationCatalog,
) -> Option<toml::Value> {
    let label = safe_relative_path(relative);
    let absolute = root.join(relative);
    let source = match read_configuration_file(&absolute) {
        Ok(Some(source)) => source,
        Ok(None) => return None,
        Err(_) => {
            report.record(ConfigurationValidationDiagnostic {
                severity: ConfigurationValidationSeverity::Error,
                scope,
                path: label,
                message: "配置文件不可读取".into(),
                line: None,
                column: None,
                key: None,
                recovery: Some("检查文件权限或从备份恢复该文件。".to_owned()),
            });
            return None;
        }
    };
    if let Err(failure) = validate_document_with_host_types(&document_path, &source, host_types) {
        report.record(ConfigurationValidationDiagnostic {
            severity: ConfigurationValidationSeverity::Error,
            scope,
            path: label,
            message: failure.message.into(),
            line: failure.line,
            column: failure.column,
            key: None,
            recovery: Some("修复报告中的文件后重新运行配置校验。".to_owned()),
        });
        return None;
    }
    match toml::from_str(&source) {
        Ok(value) => Some(value),
        Err(_) => {
            report.record(ConfigurationValidationDiagnostic {
                severity: ConfigurationValidationSeverity::Error,
                scope,
                path: label,
                message: "配置文档无法解析".into(),
                line: None,
                column: None,
                key: None,
                recovery: Some("修复报告中的文件后重新运行配置校验。".to_owned()),
            });
            None
        }
    }
}

/// Only `.toml` files located in the specified directory are enumerated. If the directory is damaged, it will be treated as a diagnostic issue, rather than an empty list.
///
/// @author kongweiguang
fn validation_directory_files(
    root: &Path,
    relative_directory: &str,
    kind: ConfigDirectoryKind,
    report: &mut ConfigurationValidationReport,
) -> Vec<ValidationFile> {
    let scope = match kind {
        ConfigDirectoryKind::Profiles => ConfigurationValidationScope::Profiles,
        ConfigDirectoryKind::Hosts => ConfigurationValidationScope::Hosts,
        ConfigDirectoryKind::Snippets => ConfigurationValidationScope::Snippets,
        ConfigDirectoryKind::Workflows => ConfigurationValidationScope::Workflows,
    };
    let directory = root.join(relative_directory);
    let link_metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            report.record(ConfigurationValidationDiagnostic {
                severity: ConfigurationValidationSeverity::Error,
                scope,
                path: relative_directory.into(),
                message: "配置目录不可读取".into(),
                line: None,
                column: None,
                key: None,
                recovery: Some("检查目录权限或从备份恢复配置目录。".to_owned()),
            });
            return Vec::new();
        }
    };
    let metadata = if link_metadata.file_type().is_symlink() {
        match fs::metadata(&directory) {
            Ok(metadata) => metadata,
            Err(_) => {
                report.record(ConfigurationValidationDiagnostic {
                    severity: ConfigurationValidationSeverity::Error,
                    scope,
                    path: relative_directory.into(),
                    message: "配置目录链接不可读取".into(),
                    line: None,
                    column: None,
                    key: None,
                    recovery: Some("修复目录链接或从备份恢复配置目录。".to_owned()),
                });
                return Vec::new();
            }
        }
    } else {
        link_metadata
    };
    if !metadata.is_dir() {
        report.record(ConfigurationValidationDiagnostic {
            severity: ConfigurationValidationSeverity::Error,
            scope,
            path: relative_directory.into(),
            message: "配置路径不是目录".into(),
            line: None,
            column: None,
            key: None,
            recovery: Some("将该路径恢复为配置目录。".to_owned()),
        });
        return Vec::new();
    }
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(_) => {
            report.record(ConfigurationValidationDiagnostic {
                severity: ConfigurationValidationSeverity::Error,
                scope,
                path: relative_directory.into(),
                message: "配置目录不可读取".into(),
                line: None,
                column: None,
                key: None,
                recovery: Some("检查目录权限或从备份恢复配置目录。".to_owned()),
            });
            return Vec::new();
        }
    };
    let mut entries = entries.collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.as_ref().map(|entry| entry.file_name()).ok());
    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                report.record(ConfigurationValidationDiagnostic {
                    severity: ConfigurationValidationSeverity::Error,
                    scope,
                    path: relative_directory.into(),
                    message: "配置目录中存在不可读取的项目".into(),
                    line: None,
                    column: None,
                    key: None,
                    recovery: Some("检查目录权限并重新运行配置校验。".to_owned()),
                });
                continue;
            }
        };
        let path = entry.path();
        if path.extension() != Some(OsStr::new("toml"))
            || (kind == ConfigDirectoryKind::Hosts
                && entry.file_name() == OsStr::new("groups.toml"))
        {
            continue;
        }
        let relative = PathBuf::from(relative_directory).join(entry.file_name());
        let label = safe_relative_path(&relative);
        let Some(id) = path.file_stem().and_then(OsStr::to_str) else {
            report.record(ConfigurationValidationDiagnostic {
                severity: ConfigurationValidationSeverity::Error,
                scope,
                path: label,
                message: "配置文件名无效".into(),
                line: None,
                column: None,
                key: None,
                recovery: Some("将文件重命名为有效配置 ID 后重试。".to_owned()),
            });
            continue;
        };
        files.push(ValidationFile {
            path: kind.document_path(id),
            relative,
            label,
        });
    }
    files
}

/// The steps for reusing the old configuration tool involve maintaining uniqueness and an ascending order of execution. However, the diagnostic output does not include details about the specific steps that the user has performed.
///
/// @author kongweiguang
fn validate_workflow_sequence(
    value: &toml::Value,
    path: &str,
    report: &mut ConfigurationValidationReport,
) {
    let Some(steps) = value.get("steps").and_then(toml::Value::as_array) else {
        return;
    };
    let mut ids = std::collections::BTreeSet::new();
    let mut previous_sort_order = None;
    for step in steps {
        let Some(table) = step.as_table() else {
            continue;
        };
        if let Some(id) = table.get("id").and_then(toml::Value::as_str)
            && !ids.insert(id)
        {
            report.record(ConfigurationValidationDiagnostic {
                severity: ConfigurationValidationSeverity::Error,
                scope: ConfigurationValidationScope::Workflows,
                path: path.into(),
                message: "duplicate workflow step id".into(),
                line: None,
                column: None,
                key: Some("steps.id".to_owned()),
                recovery: Some("Make each workflow step id unique within the workflow.".to_owned()),
            });
        }
        if let Some(sort_order) = table.get("sort_order").and_then(toml::Value::as_integer) {
            if previous_sort_order.is_some_and(|previous| sort_order <= previous) {
                report.record(ConfigurationValidationDiagnostic {
                    severity: ConfigurationValidationSeverity::Error,
                    scope: ConfigurationValidationScope::Workflows,
                    path: path.into(),
                    message: "workflow step sort_order must increase".into(),
                    line: None,
                    column: None,
                    key: Some("steps.sort_order".to_owned()),
                    recovery: Some(
                        "Sort workflow steps by increasing sort_order values.".to_owned(),
                    ),
                });
            }
            previous_sort_order = Some(sort_order);
        }
    }
}

/// Read and verify the key startup documents; any TOML data is not written to logs or made publicly available for recovery purposes.
fn inspect_startup_file(
    root: &Path,
    relative: &Path,
    document_path: ConfigDocumentPath,
    issues: &mut Vec<ConfigurationIssue>,
    host_types: Option<&HostConfigurationCatalog>,
) {
    let display_path = safe_relative_path(relative);
    let absolute = root.join(relative);
    let source = match read_configuration_file(&absolute) {
        Ok(Some(source)) => source,
        Ok(None) => return,
        Err(_) => {
            issues.push(unreadable_issue(display_path));
            return;
        }
    };
    if let Err(error) = validate_document_inner(&document_path, &source, host_types) {
        issues.push(ConfigurationIssue {
            relative_path: display_path,
            kind: error.kind,
            line: error.line,
            column: error.column,
        });
    }
}

/// Perform security checks for required fields in TOML, schema, and profile files, as well as checks related to host credentials, based on the type of document.
///
/// @author kongweiguang
pub(super) fn validate_document(
    path: &ConfigDocumentPath,
    source: &str,
) -> Result<(), ValidationFailure> {
    validate_document_inner(path, source, None)
}

/// The directory-based interface can be used for reading, writing, and migration purposes. If the extension codec fails, the existing recovery process will be invoked.
pub(super) fn validate_document_with_host_types(
    path: &ConfigDocumentPath,
    source: &str,
    host_types: &HostConfigurationCatalog,
) -> Result<(), ValidationFailure> {
    validate_document_inner(path, source, Some(host_types))
}

/// The TOML basic contract is always verified by the host. Only those providers who have registered can interpret their own business fields.
fn validate_document_inner(
    path: &ConfigDocumentPath,
    source: &str,
    host_types: Option<&HostConfigurationCatalog>,
) -> Result<(), ValidationFailure> {
    let value = toml::from_str::<toml::Value>(source).map_err(|error| {
        let (line, column) = error
            .span()
            .map(|span| line_column(source, span.start))
            .map_or((None, None), |(line, column)| (Some(line), Some(column)));
        ValidationFailure::with_source(ConfigurationIssueKind::MalformedToml, line, column, error)
    })?;
    let table = value.as_table().ok_or_else(|| {
        ValidationFailure::plain(
            ConfigurationIssueKind::MalformedToml,
            Some(1),
            Some(1),
            "TOML 根节点必须是表",
        )
    })?;
    if path.relative_path().is_err() {
        return Err(ValidationFailure::plain(
            ConfigurationIssueKind::MalformedToml,
            Some(1),
            Some(1),
            "配置文件名不受支持",
        ));
    }
    let expected = if matches!(path, ConfigDocumentPath::Host(_)) {
        HOST_SCHEMA_VERSION
    } else {
        SETTINGS_SCHEMA_VERSION
    };
    let schema_version = table
        .get("schema_version")
        .and_then(toml::Value::as_integer)
        .ok_or_else(|| {
            ValidationFailure::plain(
                ConfigurationIssueKind::UnsupportedSchema,
                Some(1),
                Some(1),
                "配置缺少有效 schema_version",
            )
        })?;
    if schema_version != expected {
        return Err(ValidationFailure::plain(
            ConfigurationIssueKind::UnsupportedSchema,
            Some(1),
            Some(1),
            "配置 schema_version 不受支持",
        ));
    }

    if let Some(expected_id) = document_id(path)
        && table.get("id").and_then(toml::Value::as_str) != Some(expected_id)
    {
        return Err(ValidationFailure::plain(
            ConfigurationIssueKind::MalformedToml,
            Some(1),
            Some(1),
            "配置文件中的 id 必须与文件名一致",
        ));
    }
    match path {
        ConfigDocumentPath::Settings => validate_settings_fields(source)?,
        ConfigDocumentPath::Profile(_) => validate_profile_fields(table)?,
        ConfigDocumentPath::HostGroups => validate_host_groups(table)?,
        ConfigDocumentPath::Host(_) => {
            let protocol = table
                .get("protocol")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| {
                    ValidationFailure::plain(
                        ConfigurationIssueKind::MalformedToml,
                        Some(1),
                        Some(1),
                        "主机必须显式声明 protocol",
                    )
                })?;
            if matches!(
                protocol,
                "ssh" | "sftp" | "rdp" | "telnet" | "serial" | "local"
            ) {
                if let Some(catalog) = host_types {
                    let host_type = catalog
                        .get("kerminal", protocol)
                        .ok_or_else(|| invalid_configuration_shape("缺少内置主机类型"))?;
                    host_type
                        .codec
                        .decode(HOST_SCHEMA_VERSION as u32, &value)
                        .map_err(|_| invalid_configuration_shape("内置主机配置无效"))?;
                } else {
                    validate_builtin_host_configuration(protocol, &value)?;
                }
            } else {
                validate_extension_host_configuration(table, protocol, host_types)?;
            }
            if contains_inline_secret(&value) {
                return Err(ValidationFailure::plain(
                    ConfigurationIssueKind::MalformedToml,
                    Some(1),
                    Some(1),
                    "主机凭据必须通过 vault 引用",
                ));
            }
        }
        ConfigDocumentPath::Snippet(_) => validate_snippet_fields(table)?,
        ConfigDocumentPath::Workflow(_) => validate_workflow_fields(table)?,
    }
    Ok(())
}

/// The built-in codec continues to check the fields in the original schema v3. The six types of hosts already exist, and no changes are made to them.
pub(super) fn validate_builtin_host_configuration(
    protocol: &str,
    value: &toml::Value,
) -> Result<(), ValidationFailure> {
    let table = value
        .as_table()
        .ok_or_else(|| invalid_configuration_shape("主机配置必须是表"))?;
    if table.get("protocol").and_then(toml::Value::as_str) != Some(protocol) {
        return Err(invalid_configuration_shape("主机类型与 codec 不匹配"));
    }
    if protocol == "local" {
        validate_local_host_fields(table)
    } else {
        validate_host_fields(table, protocol)
    }
}

/// For providers that have not been installed, only the common envelope is verified. For those that have been installed, it is also necessary to successfully decode their proprietary fields.
fn validate_extension_host_configuration(
    table: &toml::map::Map<String, toml::Value>,
    type_id: &str,
    host_types: Option<&HostConfigurationCatalog>,
) -> Result<(), ValidationFailure> {
    validate_required_fields(
        table,
        &[
            ("name", ValueKind::String),
            ("provider_id", ValueKind::String),
            ("configuration_version", ValueKind::Integer),
            ("configuration", ValueKind::Table),
            ("sort_order", ValueKind::Integer),
            ("created_at", ValueKind::String),
            ("updated_at", ValueKind::String),
        ],
        "插件主机字段缺失或类型无效",
    )?;
    validate_optional_fields(
        table,
        &[("group_id", ValueKind::String)],
        "插件主机分组无效",
    )?;
    let provider_id = table
        .get("provider_id")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| invalid_configuration_shape("主机提供方无效"))?;
    let version = table
        .get("configuration_version")
        .and_then(toml::Value::as_integer)
        .and_then(|version| u32::try_from(version).ok())
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid_configuration_shape("插件主机版本无效"))?;
    if !valid_host_type_id(type_id) || !valid_host_type_id(provider_id) || provider_id == "kerminal"
    {
        return Err(invalid_configuration_shape("主机类型或提供方标识无效"));
    }
    if let Some(host_type) = host_types.and_then(|catalog| catalog.get(provider_id, type_id)) {
        let configuration = table
            .get("configuration")
            .ok_or_else(|| invalid_configuration_shape("插件主机配置缺失"))?;
        host_type
            .codec
            .decode(version, configuration)
            .map_err(|_| invalid_configuration_shape("插件主机配置无效"))?;
    }
    Ok(())
}

/// During startup, verify the known fields using the same type of projection as used in the application. The plugin module only verifies the namespace, to ensure that data from missing plugins is still preserved.
fn validate_settings_fields(source: &str) -> Result<(), ValidationFailure> {
    super::plugin_settings::validate_namespaces(source)
        .map_err(|_| invalid_configuration_shape("插件设置命名空间无效"))?;
    let settings = super::settings::decode_settings(source).map_err(|error| {
        let (line, column) = error
            .span()
            .map(|span| line_column(source, span.start))
            .map_or((None, None), |(line, column)| (Some(line), Some(column)));
        ValidationFailure::with_source(ConfigurationIssueKind::MalformedToml, line, column, error)
    })?;
    settings
        .validated()
        .map(|_| ())
        .map_err(|source| ValidationFailure {
            kind: ConfigurationIssueKind::MalformedToml,
            line: None,
            column: None,
            message: "设置字段或取值无效",
            source: Some(Box::new(source)),
        })
}

/// Verifies the mandatory field types in the current schema/profile. Unknown fields can be left unchanged.
fn validate_profile_fields(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    if table.contains_key("sidebar_group_id") {
        return Err(invalid_configuration_shape("Profile 不支持主机分组"));
    }
    let required = [
        ("id", ValueKind::String),
        ("name", ValueKind::String),
        ("shell", ValueKind::String),
        ("is_default", ValueKind::Boolean),
        ("sort_order", ValueKind::Integer),
        ("created_at", ValueKind::String),
        ("updated_at", ValueKind::String),
    ];
    for (field, kind) in required {
        let matches = table.get(field).is_some_and(|value| kind.matches(value));
        if !matches {
            return Err(ValidationFailure::plain(
                ConfigurationIssueKind::MalformedToml,
                Some(1),
                Some(1),
                "profile 缺少有效必填字段",
            ));
        }
    }
    Ok(())
}

/// The local host does not carry any information about remote endpoints, credentials, or the environment itself. All references to environments must point to the same host.
///
/// @author kongweiguang
fn validate_local_host_fields(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    validate_required_fields(
        table,
        &[
            ("id", ValueKind::String),
            ("name", ValueKind::String),
            ("sort_order", ValueKind::Integer),
            ("created_at", ValueKind::String),
            ("updated_at", ValueKind::String),
            ("local", ValueKind::Table),
        ],
        "本地主机字段缺失或类型无效",
    )?;
    validate_optional_fields(
        table,
        &[
            ("group_id", ValueKind::String),
            ("migration_origin", ValueKind::String),
        ],
        "本地主机元数据类型无效",
    )?;
    if [
        "host",
        "port",
        "username",
        "auth_type",
        "credential_ref",
        "secret_ref",
        "key_passphrase_ref",
        "serial",
        "ssh_options",
        "rdp_options",
        "env",
        "environment",
    ]
    .iter()
    .any(|field| table.contains_key(*field))
    {
        return Err(invalid_configuration_shape(
            "本地主机不能包含远程连接或环境明文",
        ));
    }
    let Some(local) = table.get("local").and_then(toml::Value::as_table) else {
        return Err(invalid_configuration_shape("本地主机启动配置无效"));
    };
    if local.contains_key("env") || local.contains_key("environment") {
        return Err(invalid_configuration_shape(
            "本地主机环境必须使用 vault 引用",
        ));
    }
    validate_required_fields(
        local,
        &[
            ("shell", ValueKind::String),
            ("args", ValueKind::StringArray),
        ],
        "本地主机启动字段无效",
    )?;
    validate_optional_fields(
        local,
        &[
            ("cwd", ValueKind::String),
            ("environment_ref", ValueKind::String),
        ],
        "本地主机启动字段类型无效",
    )?;
    let shell = local
        .get("shell")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    let name = table
        .get("name")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    if name.trim().is_empty()
        || name.len() > 256
        || name.contains('\0')
        || shell.trim().is_empty()
        || shell.len() > 1024
        || shell.contains('\0')
        || local
            .get("cwd")
            .and_then(toml::Value::as_str)
            .is_some_and(|cwd| cwd.len() > 4096 || cwd.contains('\0'))
        || local
            .get("args")
            .and_then(toml::Value::as_array)
            .is_some_and(|args| {
                args.iter().any(|arg| {
                    arg.as_str()
                        .is_none_or(|arg| arg.len() > 16 * 1024 || arg.contains('\0'))
                })
            })
    {
        return Err(invalid_configuration_shape("本地主机启动字段超出限制"));
    }
    if let Some(origin) = table.get("migration_origin").and_then(toml::Value::as_str)
        && (origin.len() != 64
            || !origin
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        return Err(invalid_configuration_shape("本地主机迁移来源标记无效"));
    }
    if let Some(raw) = local.get("environment_ref").and_then(toml::Value::as_str) {
        let host_id = table
            .get("id")
            .and_then(toml::Value::as_str)
            .and_then(|id| HostId::parse(id).ok())
            .ok_or_else(|| invalid_configuration_shape("本地主机标识无效"))?;
        let reference = CredentialRef::new(raw)
            .map_err(|_| invalid_configuration_shape("本地主机环境引用无效"))?;
        validate_local_environment_reference(&host_id, &reference)
            .map_err(|_| invalid_configuration_shape("本地主机环境引用不匹配"))?;
    }
    Ok(())
}

/// Verified the structured format of the hosts/groups.toml file. The groups field contains an empty list, which is consistent with the default behavior in older documents.
fn validate_host_groups(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    let Some(groups) = table.get("groups") else {
        return Ok(());
    };
    let Some(groups) = groups.as_array() else {
        return Err(invalid_configuration_shape("主机分组列表类型无效"));
    };
    for group in groups {
        let Some(group) = group.as_table() else {
            return Err(invalid_configuration_shape("主机分组结构无效"));
        };
        validate_required_fields(
            group,
            &[
                ("id", ValueKind::String),
                ("name", ValueKind::String),
                ("sort_order", ValueKind::Integer),
                ("created_at", ValueKind::String),
                ("updated_at", ValueKind::String),
            ],
            "主机分组字段缺失或类型无效",
        )?;
    }
    Ok(())
}

/// Verified that the protocol fields and optional remarks of the schema v3 host are correct. All other non-reserved keys will remain retained by the original repository.
///
/// @author kongweiguang
fn validate_host_fields(
    table: &toml::map::Map<String, toml::Value>,
    protocol: &str,
) -> Result<(), ValidationFailure> {
    validate_required_fields(
        table,
        &[
            ("id", ValueKind::String),
            ("name", ValueKind::String),
            ("auth_type", ValueKind::String),
            ("sort_order", ValueKind::Integer),
            ("created_at", ValueKind::String),
            ("updated_at", ValueKind::String),
        ],
        "主机字段缺失或类型无效",
    )?;

    if protocol == "serial" {
        if ["host", "port", "username"]
            .iter()
            .any(|field| table.contains_key(*field))
        {
            return Err(invalid_configuration_shape(
                "串口主机不得重复声明网络 endpoint 字段",
            ));
        }
        validate_serial_fields(table)?;
    } else {
        validate_required_fields(
            table,
            &[
                ("host", ValueKind::String),
                ("port", ValueKind::Integer),
                ("username", ValueKind::String),
            ],
            "网络主机 endpoint 字段缺失或类型无效",
        )?;
        let port = table.get("port").and_then(toml::Value::as_integer);
        if !port.is_some_and(|port| (1..=u16::MAX as i64).contains(&port)) {
            return Err(invalid_configuration_shape("主机端口类型无效"));
        }
        if table.contains_key("serial") {
            return Err(invalid_configuration_shape("非串口主机不得声明 serial 表"));
        }
    }
    validate_optional_fields(
        table,
        &[
            ("group_id", ValueKind::String),
            ("credential_ref", ValueKind::String),
            ("secret_ref", ValueKind::String),
            ("key_passphrase_ref", ValueKind::String),
            ("note", ValueKind::String),
            ("tags", ValueKind::StringArray),
            ("ssh_options", ValueKind::Table),
            ("rdp_options", ValueKind::Table),
            ("serial", ValueKind::Table),
        ],
        "主机扩展字段类型无效",
    )?;
    validate_host_auth_fields(table, protocol)?;
    if table
        .get("note")
        .and_then(toml::Value::as_str)
        .is_some_and(|note| !host_note_is_valid(note))
    {
        return Err(invalid_configuration_shape(
            "主机备注不能超过 4096 个字符或包含不支持的控制字符",
        ));
    }
    if table
        .get("tags")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .any(is_reserved_serial_host_tag)
    {
        return Err(invalid_configuration_shape(
            "串口参数必须使用 serial 表，tags 只能保存用户标签",
        ));
    }
    validate_host_connection_options(table)?;
    Ok(())
}

/// The parsing layer and startup verification share the same allowlist, and credentials that do not support certain protocols or authentication modes will be rejected.
///
/// Only the known reference fields are constrained here. The remaining unknown extended fields
/// remain stored in the original repository. `none` is only applicable to SSH/SFTP communications.
/// It is essential to ensure that no credentials are required for access, to avoid misunderstanding
/// explicit authentication as a requirement for credentials or the need to hide old credentials.
/// @author kongweiguang
fn validate_host_auth_fields(
    table: &toml::map::Map<String, toml::Value>,
    protocol: &str,
) -> Result<(), ValidationFailure> {
    let auth_type = table
        .get("auth_type")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    if table
        .get("credential_ref")
        .and_then(toml::Value::as_str)
        .is_some_and(|path| !is_valid_private_key_path_str(path))
    {
        return Err(invalid_configuration_shape("主机私钥路径无效"));
    }
    let fields = AuthenticationFieldPresence::new(
        table.contains_key("secret_ref"),
        table.contains_key("credential_ref"),
        table.contains_key("key_passphrase_ref"),
    );
    match validate_authentication_fields_for_protocol_name(protocol, auth_type, fields) {
        Ok(_) => Ok(()),
        Err(AuthenticationFieldError::UnsupportedMode) => {
            Err(invalid_configuration_shape("主机认证方式与协议不匹配"))
        }
        Err(AuthenticationFieldError::InvalidFieldCombination) => {
            Err(invalid_configuration_shape("主机认证字段与认证模式不匹配"))
        }
    }
}

/// The current options are validated uniformly at the file entry level, ensuring that while the UI can be saved, external editors cannot circumvent these restrictions. Unknown extension fields are still allowed.
///
/// @author kongweiguang
fn validate_host_connection_options(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    if let Some(ssh) = table.get("ssh_options").and_then(toml::Value::as_table) {
        validate_optional_fields(
            ssh,
            &[
                ("terminal", ValueKind::Table),
                ("sftp", ValueKind::Table),
                ("jump_hosts", ValueKind::TableArray),
            ],
            "SSH 选项表类型无效",
        )?;
        if let Some(jump_hosts) = ssh.get("jump_hosts") {
            let entries = jump_hosts
                .as_array()
                .ok_or_else(|| invalid_configuration_shape("跳板主机配置必须为表数组"))?;
            for jump in entries {
                let jump = jump
                    .as_table()
                    .ok_or_else(|| invalid_configuration_shape("跳板主机配置必须为表"))?;
                validate_required_fields(
                    jump,
                    &[("host", ValueKind::String)],
                    "跳板主机字段缺失或类型无效",
                )?;
                validate_optional_fields(
                    jump,
                    &[
                        ("name", ValueKind::String),
                        ("port", ValueKind::Integer),
                        ("username", ValueKind::String),
                        ("auth_type", ValueKind::String),
                        ("credential_ref", ValueKind::String),
                        ("secret_ref", ValueKind::String),
                        ("key_passphrase_ref", ValueKind::String),
                    ],
                    "跳板主机字段类型无效",
                )?;
                if jump
                    .get("credential_ref")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|path| !is_valid_private_key_path_str(path))
                {
                    return Err(invalid_configuration_shape("跳板私钥路径无效"));
                }
                let auth_type = jump
                    .get("auth_type")
                    .and_then(toml::Value::as_str)
                    .unwrap_or("agent");
                let fields = AuthenticationFieldPresence::new(
                    jump.contains_key("secret_ref"),
                    jump.contains_key("credential_ref"),
                    jump.contains_key("key_passphrase_ref"),
                );
                match validate_authentication_fields_for_protocol_name("ssh", auth_type, fields) {
                    Ok(_) => {}
                    Err(AuthenticationFieldError::UnsupportedMode) => {
                        return Err(invalid_configuration_shape("跳板认证方式与协议不匹配"));
                    }
                    Err(AuthenticationFieldError::InvalidFieldCombination) => {
                        return Err(invalid_configuration_shape("跳板认证字段与认证模式不匹配"));
                    }
                }
            }
        }
        if let Some(terminal) = ssh.get("terminal").and_then(toml::Value::as_table) {
            validate_optional_fields(
                terminal,
                &[
                    ("connect_timeout_seconds", ValueKind::Integer),
                    ("keepalive_seconds", ValueKind::Integer),
                    ("term", ValueKind::String),
                    ("working_directory", ValueKind::String),
                    ("forward_agent", ValueKind::Boolean),
                    ("host_key_policy", ValueKind::String),
                ],
                "SSH 终端选项类型无效",
            )?;
            if terminal
                .get("host_key_policy")
                .and_then(toml::Value::as_str)
                .is_some_and(|policy| !matches!(policy, "autoTrust" | "strict"))
            {
                return Err(invalid_configuration_shape("SSH 主机密钥策略无效"));
            }
            for (key, minimum) in [("connect_timeout_seconds", 1), ("keepalive_seconds", 0)] {
                if terminal
                    .get(key)
                    .and_then(toml::Value::as_integer)
                    .is_some_and(|value| !(minimum..=600).contains(&value))
                {
                    return Err(invalid_configuration_shape("SSH 超时或心跳范围无效"));
                }
            }
            if terminal
                .get("term")
                .and_then(toml::Value::as_str)
                .is_some_and(|value| {
                    value.is_empty()
                        || value.len() > 128
                        || value
                            .chars()
                            .any(|character| character.is_whitespace() || character.is_control())
                })
                || terminal
                    .get("working_directory")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|value| {
                        value.trim().is_empty() || value.chars().any(char::is_control)
                    })
            {
                return Err(invalid_configuration_shape("SSH 终端类型或目录无效"));
            }
        }
        if let Some(sftp) = ssh.get("sftp").and_then(toml::Value::as_table) {
            validate_optional_fields(
                sftp,
                &[
                    ("enabled", ValueKind::Boolean),
                    ("preserve_mtime", ValueKind::Boolean),
                    ("follow_source_symlinks", ValueKind::Boolean),
                    ("local_start_directory", ValueKind::String),
                    ("remote_start_directory", ValueKind::String),
                    ("concurrency", ValueKind::Integer),
                ],
                "SFTP 选项类型无效",
            )?;
            if sftp
                .get("concurrency")
                .and_then(toml::Value::as_integer)
                .is_some_and(|value| !(1..=8).contains(&value))
                || sftp
                    .get("local_start_directory")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|value| {
                        value.trim().is_empty()
                            || !Path::new(value).is_absolute()
                            || value.chars().any(char::is_control)
                    })
                || sftp
                    .get("remote_start_directory")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|value| {
                        !value.starts_with('/')
                            || value.contains('\\')
                            || value.split('/').any(|part| part == "..")
                            || value.chars().any(char::is_control)
                    })
            {
                return Err(invalid_configuration_shape("SFTP 目录或并发范围无效"));
            }
        }
    }
    if let Some(rdp) = table.get("rdp_options").and_then(toml::Value::as_table) {
        validate_optional_fields(
            rdp,
            &[
                ("client_mode", ValueKind::String),
                ("shared_folders", ValueKind::TableArray),
                ("fullscreen", ValueKind::Boolean),
                ("width", ValueKind::Integer),
                ("height", ValueKind::Integer),
            ],
            "RDP 显示选项类型无效",
        )?;
        if rdp
            .get("client_mode")
            .and_then(toml::Value::as_str)
            .is_some_and(|mode| !matches!(mode, "embedded" | "external"))
        {
            return Err(invalid_configuration_shape(
                "RDP client_mode 必须为 embedded 或 external",
            ));
        }
        validate_rdp_shared_folders(rdp)?;
        if rdp.contains_key("width") != rdp.contains_key("height")
            || rdp
                .get("width")
                .and_then(toml::Value::as_integer)
                .is_some_and(|value| !(640..=8192).contains(&value))
            || rdp
                .get("height")
                .and_then(toml::Value::as_integer)
                .is_some_and(|value| !(480..=8192).contains(&value))
        {
            return Err(invalid_configuration_shape(
                "RDP 尺寸必须成对且在支持范围内",
            ));
        }
    }
    Ok(())
}

/// First, verify the structure of TOML. Then, reuse the rules for shared directories at the application layer, ensuring that manual configurations are consistent with those defined in the editor.
/// @author kongweiguang
fn validate_rdp_shared_folders(
    rdp: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    let Some(values) = rdp.get("shared_folders").and_then(toml::Value::as_array) else {
        return Ok(());
    };
    let mut folders = Vec::with_capacity(values.len().min(17));
    if values.len() > 16 {
        return Err(invalid_configuration_shape("RDP 共享目录最多允许 16 个"));
    }
    for value in values {
        let table = value
            .as_table()
            .ok_or_else(|| invalid_configuration_shape("RDP 共享目录必须为表"))?;
        validate_required_fields(
            table,
            &[("name", ValueKind::String), ("path", ValueKind::String)],
            "RDP 共享目录需要字符串名称和路径",
        )?;
        validate_optional_fields(
            table,
            &[("read_only", ValueKind::Boolean)],
            "RDP 共享目录 read_only 必须为布尔值",
        )?;
        folders.push(RdpSharedFolder {
            name: table["name"].as_str().unwrap_or_default().to_owned(),
            path: PathBuf::from(table["path"].as_str().unwrap_or_default()),
            read_only: table
                .get("read_only")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false),
        });
    }
    RdpDisplayOptions::validate_shared_folders(&folders)
        .map_err(|_| invalid_configuration_shape("RDP 共享目录名称或路径无效"))
}

/// The serial port target is verified using the current format for field names, types, and enumeration values. No old short aliases are provided, and default values are not used in the verification process.
fn validate_serial_fields(
    host: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    let serial = host
        .get("serial")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| invalid_configuration_shape("串口主机必须声明 serial 表"))?;
    validate_required_fields(
        serial,
        &[
            ("device", ValueKind::String),
            ("baud_rate", ValueKind::Integer),
            ("data_bits", ValueKind::Integer),
            ("stop_bits", ValueKind::Integer),
            ("parity", ValueKind::String),
            ("flow_control", ValueKind::String),
        ],
        "串口参数字段缺失或类型无效",
    )?;
    let device = serial.get("device").and_then(toml::Value::as_str);
    let baud_rate = serial.get("baud_rate").and_then(toml::Value::as_integer);
    let data_bits = serial.get("data_bits").and_then(toml::Value::as_integer);
    let stop_bits = serial.get("stop_bits").and_then(toml::Value::as_integer);
    let parity = serial.get("parity").and_then(toml::Value::as_str);
    let flow_control = serial.get("flow_control").and_then(toml::Value::as_str);
    if !device.is_some_and(|value| {
        !value.trim().is_empty() && value.trim() == value && !value.chars().any(char::is_control)
    }) || !baud_rate.is_some_and(|value| (300..=4_000_000).contains(&value))
        || !data_bits.is_some_and(|value| (5..=8).contains(&value))
        || !stop_bits.is_some_and(|value| matches!(value, 1 | 2))
        || !parity.is_some_and(|value| matches!(value, "none" | "odd" | "even"))
        || !flow_control.is_some_and(|value| matches!(value, "none" | "xonxoff" | "rtscts"))
    {
        return Err(invalid_configuration_shape("串口参数取值无效"));
    }
    Ok(())
}

/// Verified that the basic fields and optional extended fields in the v1 schema are correctly defined. Additionally, the default values and recommended options for the “secret” field have been validated.
fn validate_snippet_fields(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    validate_required_fields(
        table,
        &[
            ("id", ValueKind::String),
            ("title", ValueKind::String),
            ("command", ValueKind::String),
            ("scope", ValueKind::String),
            ("sort_order", ValueKind::Integer),
            ("created_at", ValueKind::String),
            ("updated_at", ValueKind::String),
        ],
        "片段字段缺失或类型无效",
    )?;
    validate_scope(table, "scope", "片段作用域无效")?;
    validate_optional_fields(
        table,
        &[
            ("description", ValueKind::String),
            ("tags", ValueKind::StringArray),
            ("category", ValueKind::String),
            ("risk", ValueKind::String),
            ("default_action", ValueKind::String),
            ("variables", ValueKind::TableArray),
            ("context_bindings", ValueKind::TableArray),
            ("derived_from", ValueKind::String),
        ],
        "片段扩展字段类型无效",
    )?;
    validate_snippet_variables(table)
}

/// Verify the original TOML field structure of each segment variable, and ensure that the “secret” field has no default values or suggestions.
fn validate_snippet_variables(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    let Some(variables) = table.get("variables") else {
        return Ok(());
    };
    let Some(variables) = variables.as_array() else {
        return Err(invalid_configuration_shape("片段变量列表类型无效"));
    };
    for variable in variables {
        let Some(variable) = variable.as_table() else {
            return Err(invalid_configuration_shape("片段变量结构无效"));
        };
        validate_required_fields(
            variable,
            &[
                ("name", ValueKind::String),
                ("label", ValueKind::String),
                ("description", ValueKind::String),
                ("kind", ValueKind::String),
                ("required", ValueKind::Boolean),
                ("render_strategy", ValueKind::String),
            ],
            "片段变量字段缺失或类型无效",
        )?;
        validate_optional_fields(
            variable,
            &[
                ("default_value", ValueKind::String),
                ("suggestions", ValueKind::StringArray),
                ("validation", ValueKind::String),
                ("sensitive", ValueKind::Boolean),
            ],
            "片段变量扩展字段类型无效",
        )?;
        if variable.get("kind").and_then(toml::Value::as_str) == Some("secret") {
            let has_default = variable
                .get("default_value")
                .and_then(toml::Value::as_str)
                .is_some_and(|value| !value.is_empty());
            let has_suggestions = variable
                .get("suggestions")
                .and_then(toml::Value::as_array)
                .is_some_and(|values| !values.is_empty());
            if has_default || has_suggestions {
                return Err(invalid_configuration_shape(
                    "secret 片段变量禁止默认值或 suggestions",
                ));
            }
        }
    }
    if let Some(bindings) = table.get("context_bindings") {
        for binding in bindings.as_array().into_iter().flatten() {
            let Some(binding) = binding.as_table() else {
                return Err(invalid_configuration_shape("片段上下文绑定结构无效"));
            };
            validate_required_fields(
                binding,
                &[("kind", ValueKind::String)],
                "片段上下文绑定字段缺失或类型无效",
            )?;
            validate_optional_fields(
                binding,
                &[("target_id", ValueKind::String)],
                "片段上下文绑定字段类型无效",
            )?;
            if !binding
                .get("kind")
                .and_then(toml::Value::as_str)
                .is_some_and(|kind| matches!(kind, "global" | "workspace" | "host" | "hostGroup"))
            {
                return Err(invalid_configuration_shape("片段上下文绑定类型无效"));
            }
        }
    }
    Ok(())
}

/// Verified that the schema v1 workflow and step structure are correct; any unknown fields remain in the original TOML text.
fn validate_workflow_fields(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<(), ValidationFailure> {
    validate_required_fields(
        table,
        &[
            ("id", ValueKind::String),
            ("title", ValueKind::String),
            ("scope", ValueKind::String),
            ("sort_order", ValueKind::Integer),
            ("created_at", ValueKind::String),
            ("updated_at", ValueKind::String),
        ],
        "工作流字段缺失或类型无效",
    )?;
    validate_scope(table, "scope", "工作流作用域无效")?;
    validate_optional_fields(
        table,
        &[
            ("description", ValueKind::String),
            ("tags", ValueKind::StringArray),
            ("steps", ValueKind::TableArray),
        ],
        "工作流扩展字段类型无效",
    )?;
    if let Some(steps) = table.get("steps") {
        for step in steps.as_array().into_iter().flatten() {
            let Some(step) = step.as_table() else {
                return Err(invalid_configuration_shape("工作流步骤结构无效"));
            };
            validate_required_fields(
                step,
                &[
                    ("id", ValueKind::String),
                    ("title", ValueKind::String),
                    ("command", ValueKind::String),
                    ("requires_confirmation", ValueKind::Boolean),
                    ("sort_order", ValueKind::Integer),
                    ("created_at", ValueKind::String),
                    ("updated_at", ValueKind::String),
                ],
                "工作流步骤字段缺失或类型无效",
            )?;
            validate_optional_fields(
                step,
                &[
                    ("description", ValueKind::String),
                    ("scope", ValueKind::String),
                ],
                "工作流步骤字段类型无效",
            )?;
            if step.contains_key("scope") {
                validate_scope(step, "scope", "工作流步骤作用域无效")?;
            }
        }
    }
    Ok(())
}

/// Unified check of the enumeration scope in configuration settings, including any/local/ssh. Unknown values will be rejected without displaying their contents.
fn validate_scope(
    table: &toml::map::Map<String, toml::Value>,
    field: &str,
    message: &'static str,
) -> Result<(), ValidationFailure> {
    if table
        .get(field)
        .and_then(toml::Value::as_str)
        .is_some_and(|scope| matches!(scope, "any" | "local" | "ssh"))
    {
        Ok(())
    } else {
        Err(invalid_configuration_shape(message))
    }
}

/// Check the required keys and their native TOML types, to avoid loose conversions masking errors caused by manual editing.
fn validate_required_fields(
    table: &toml::map::Map<String, toml::Value>,
    fields: &[(&str, ValueKind)],
    message: &'static str,
) -> Result<(), ValidationFailure> {
    if fields
        .iter()
        .all(|(field, kind)| table.get(*field).is_some_and(|value| kind.matches(value)))
    {
        Ok(())
    } else {
        Err(invalid_configuration_shape(message))
    }
}

/// Check the known optional keys; other unknown keys will not be rejected or removed from the original document.
fn validate_optional_fields(
    table: &toml::map::Map<String, toml::Value>,
    fields: &[(&str, ValueKind)],
    message: &'static str,
) -> Result<(), ValidationFailure> {
    if fields
        .iter()
        .all(|(field, kind)| table.get(*field).is_none_or(|value| kind.matches(value)))
    {
        Ok(())
    } else {
        Err(invalid_configuration_shape(message))
    }
}

/// Use static security annotations to avoid errors. Avoid including values that contain secrets in TOML files.
fn invalid_configuration_shape(message: &'static str) -> ValidationFailure {
    ValidationFailure::plain(
        ConfigurationIssueKind::MalformedToml,
        Some(1),
        Some(1),
        message,
    )
}

/// Keep the old file names for configuration files named by ID, ensuring that these file names correspond to the appropriate document identifiers.
pub(super) fn document_id(path: &ConfigDocumentPath) -> Option<&str> {
    match path {
        ConfigDocumentPath::Profile(id)
        | ConfigDocumentPath::Host(id)
        | ConfigDocumentPath::Snippet(id)
        | ConfigDocumentPath::Workflow(id) => Some(id),
        ConfigDocumentPath::Settings | ConfigDocumentPath::HostGroups => None,
    }
}

/// It is prohibited to inline credentials keys for all TOML subtables. References to keys `secret_ref` and `key_passphrase_ref` are still allowed.
fn contains_inline_secret(value: &toml::Value) -> bool {
    match value {
        toml::Value::Table(table) => table.iter().any(|(key, value)| {
            let normalized = key
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>();
            matches!(
                normalized.as_str(),
                "password"
                    | "credentialsecret"
                    | "inlineprivatekey"
                    | "keypassphrase"
                    | "privatekey"
                    | "privatekeybody"
            ) || contains_inline_secret(value)
        }),
        toml::Value::Array(values) => values.iter().any(contains_inline_secret),
        _ => false,
    }
}

/// Convert the UTF-8 byte offsets of the parser into a tabular format. This allows the interface to accurately locate errors without displaying the original text.
fn line_column(source: &str, byte_offset: usize) -> (usize, usize) {
    let mut end = byte_offset.min(source.len());
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = source.get(..end).unwrap_or_default();
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix
        .rsplit_once('\n')
        .map_or(prefix.chars().count() + 1, |(_, tail)| {
            tail.chars().count() + 1
        });
    (line, column)
}

/// Content verification failed. To ensure field security, the TOML value will not be displayed in the error message.
#[derive(Debug)]
pub(super) struct ValidationFailure {
    kind: ConfigurationIssueKind,
    line: Option<usize>,
    column: Option<usize>,
    message: &'static str,
    source: Option<Box<dyn Error + Send + Sync>>,
}

impl ValidationFailure {
    /// The reasons for parsing are kept within the source chain, while only the static business details are exposed.
    fn with_source<E>(
        kind: ConfigurationIssueKind,
        line: Option<usize>,
        column: Option<usize>,
        source: E,
    ) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self {
            kind,
            line,
            column,
            message: "配置文档无法解析",
            source: Some(Box::new(source)),
        }
    }

    /// Schema or domain-related errors caused by missing parsers have been recorded.
    fn plain(
        kind: ConfigurationIssueKind,
        line: Option<usize>,
        column: Option<usize>,
        message: &'static str,
    ) -> Self {
        Self {
            kind,
            line,
            column,
            message,
            source: None,
        }
    }
}

impl std::fmt::Display for ValidationFailure {
    /// It has been diagnosed that the source may reference configuration tokens. Therefore, only static information is displayed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for ValidationFailure {
    /// Allow the internal logs to retain the original error objects provided by the parser. However, the information should not be displayed or logged in the UI.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn Error + 'static))
    }
}

#[derive(Clone, Copy)]
enum ValueKind {
    String,
    Boolean,
    Integer,
    Table,
    StringArray,
    TableArray,
}

impl ValueKind {
    /// Only native TOML types are compared; no loose conversions from strings to boolean or numerical values are performed.
    fn matches(self, value: &toml::Value) -> bool {
        match self {
            Self::String => value.is_str(),
            Self::Boolean => value.is_bool(),
            Self::Integer => value.is_integer(),
            Self::Table => value.is_table(),
            Self::StringArray => value
                .as_array()
                .is_some_and(|values| values.iter().all(toml::Value::is_str)),
            Self::TableArray => value
                .as_array()
                .is_some_and(|values| values.iter().all(toml::Value::is_table)),
        }
    }
}
