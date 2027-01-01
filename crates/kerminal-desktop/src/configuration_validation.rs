//! Offline config validation CLI; starts neither the desktop runtime nor the config repository recovery flow.
//!
//! @author kongweiguang

use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::{Path, PathBuf},
};

use kerminal_application::{
    connections::host_types::HostConfigurationCatalog, preferences::ConfigurationValidationScope,
};
use kerminal_infrastructure::configuration::ConfigurationStore;

const VALIDATE_CONFIG_ARGUMENT: &str = "--validate-config";
const INVALID_REPORT_EXIT_CODE: i32 = 1;
const COMMAND_ERROR_EXIT_CODE: i32 = 2;

/// Take over startup only when the first CLI argument matches; keep native arguments to support non-UTF-8 Windows paths.
///
/// @author kongweiguang
pub(crate) fn run_from_args<I>(arguments: I) -> Option<i32>
where
    I: IntoIterator<Item = OsString>,
{
    match parse_root_argument(arguments) {
        None => None,
        Some(Err(())) => {
            eprintln!("用法：kerminal --validate-config <root>");
            Some(COMMAND_ERROR_EXIT_CODE)
        }
        Some(Ok(root)) => Some(match crate::plugin_catalogs::offline_catalogs(&root) {
            Ok((_, host_types)) => run_validation(&root, &host_types),
            Err(error) => {
                eprintln!("配置校验无法装配插件目录：{}", error.public_message());
                COMMAND_ERROR_EXIT_CODE
            }
        }),
    }
}

/// Accept one explicit root path so the validator neither silently falls back to the default user directory nor swallows extra arguments.
///
/// @author kongweiguang
fn parse_root_argument<I>(arguments: I) -> Option<Result<PathBuf, ()>>
where
    I: IntoIterator<Item = OsString>,
{
    let mut arguments = arguments.into_iter();
    let command = arguments.next()?;
    if command.as_os_str() != OsStr::new(VALIDATE_CONFIG_ARGUMENT) {
        return None;
    }

    let Some(root) = arguments.next() else {
        return Some(Err(()));
    };
    if root.is_empty() || arguments.next().is_some() {
        return Some(Err(()));
    }
    Some(Ok(PathBuf::from(root)))
}

/// Validate with the frozen catalog and output JSON; invalid config and execution failure keep distinct exit codes.
///
/// @author kongweiguang
fn run_validation(root: &Path, host_types: &HostConfigurationCatalog) -> i32 {
    let report = match ConfigurationStore::validate_root_with_host_types(
        root,
        ConfigurationValidationScope::All,
        host_types,
    ) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("配置校验无法完成：{error}");
            return COMMAND_ERROR_EXIT_CODE;
        }
    };

    let valid = report.valid;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    if let Err(error) = serde_json::to_writer_pretty(&mut output, &report) {
        eprintln!("无法输出配置校验报告：{error}");
        return COMMAND_ERROR_EXIT_CODE;
    }
    if let Err(error) = writeln!(output) {
        eprintln!("无法输出配置校验报告：{error}");
        return COMMAND_ERROR_EXIT_CODE;
    }

    if valid { 0 } else { INVALID_REPORT_EXIT_CODE }
}

#[cfg(test)]
#[path = "../tests/support/configuration_validation_unit.rs"]
mod tests;
