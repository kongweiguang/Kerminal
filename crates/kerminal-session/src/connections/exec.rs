//! Converts the structured command into a single SSH exec shell payload.
//!
//! Russh's exec API accepts shell command strings as input. It does not support the argv semantic;
//! therefore, all parameters must be specified using the syntax specific to the target shell
//! dialect. Any unknown dialect will result in the execution being rejected.
//!
//! @author kongweiguang

use kerminal_application::connections::{ExecRequest, ShellScriptRequest};
use kerminal_domain::connections::RemoteShellDialect;

/// The encoding process requires that the original script follow shell semantics, and temporary environment variables should be injected as shell literals.
pub fn encode_shell_script(
    request: &ShellScriptRequest,
    dialect: RemoteShellDialect,
) -> Result<String, ExecEncodingError> {
    validate_atom(&request.script)?;
    for (name, value) in &request.environment {
        if !valid_environment_name(name) {
            return Err(ExecEncodingError::InvalidEnvironmentName);
        }
        validate_atom(value)?;
    }
    if request.environment.is_empty() {
        return Ok(request.script.clone());
    }

    let assignments = match dialect {
        RemoteShellDialect::Posix => request
            .environment
            .iter()
            .map(|(name, value)| format!("export {name}={}", quote_posix(value)))
            .collect::<Vec<_>>(),
        RemoteShellDialect::Fish => request
            .environment
            .iter()
            .map(|(name, value)| format!("set -gx {name} {}", quote_fish(value)))
            .collect::<Vec<_>>(),
        RemoteShellDialect::PowerShell => request
            .environment
            .iter()
            .map(|(name, value)| format!("$env:{name} = {}", quote_powershell(value)))
            .collect::<Vec<_>>(),
        RemoteShellDialect::Unknown => return Err(ExecEncodingError::UnknownShellDialect),
    };
    let separator = match dialect {
        RemoteShellDialect::Posix | RemoteShellDialect::Fish | RemoteShellDialect::PowerShell => {
            ";\n"
        }
        RemoteShellDialect::Unknown => return Err(ExecEncodingError::UnknownShellDialect),
    };
    let mut command = assignments.join(separator);
    if !request.script.is_empty() {
        command.push_str(separator);
        command.push_str(&request.script);
    }
    Ok(command)
}

/// Use the shell-specific security coding practices, parameters, environment variables, and working directory specified in the trusted host profile.
pub fn encode_exec_command(
    request: &ExecRequest,
    dialect: RemoteShellDialect,
) -> Result<String, ExecEncodingError> {
    if request.program.is_empty() {
        return Err(ExecEncodingError::EmptyProgram);
    }
    if request.program.starts_with('-') {
        return Err(ExecEncodingError::OptionLikeProgram);
    }
    validate_atom(&request.program)?;
    for argument in &request.args {
        validate_atom(argument)?;
    }
    for (name, value) in &request.environment {
        if !valid_environment_name(name) {
            return Err(ExecEncodingError::InvalidEnvironmentName);
        }
        validate_atom(value)?;
    }
    if let Some(path) = &request.working_directory {
        validate_atom(path)?;
    }

    match dialect {
        RemoteShellDialect::Posix => encode_posix(request),
        RemoteShellDialect::Fish => encode_fish(request),
        RemoteShellDialect::PowerShell => encode_powershell(request),
        RemoteShellDialect::Unknown => Err(ExecEncodingError::UnknownShellDialect),
    }
}

/// Optional initial commands for interactive PTY encoding, or specify the current working directory. If no current working directory is provided, the native shell request will be retained.
pub(crate) fn encode_terminal_shell_command(
    command: Option<&str>,
    working_directory: Option<&str>,
    dialect: RemoteShellDialect,
) -> Result<Option<String>, ExecEncodingError> {
    if let Some(command) = command {
        validate_atom(command)?;
    }
    let Some(directory) = working_directory else {
        return Ok(command.map(str::to_owned));
    };
    validate_atom(directory)?;
    let prefix = match dialect {
        RemoteShellDialect::Posix => {
            format!("cd {}", quote_posix(&normalize_posix_path(directory)))
        }
        RemoteShellDialect::PowerShell => {
            format!("Set-Location -LiteralPath {}", quote_powershell(directory))
        }
        RemoteShellDialect::Fish => format!("cd -- {}", quote_fish(directory)),
        RemoteShellDialect::Unknown => return Err(ExecEncodingError::UnknownShellDialect),
    };
    let tail = command.map(str::to_owned).unwrap_or_else(|| match dialect {
        RemoteShellDialect::Posix => "exec \"${SHELL:-/bin/sh}\" -l".to_owned(),
        RemoteShellDialect::Fish => "exec fish -l".to_owned(),
        RemoteShellDialect::PowerShell => "powershell.exe -NoLogo".to_owned(),
        RemoteShellDialect::Unknown => String::new(),
    });
    Ok(Some(match dialect {
        RemoteShellDialect::Posix | RemoteShellDialect::Fish => format!("{prefix} && {tail}"),
        RemoteShellDialect::PowerShell => format!("{prefix}; {tail}"),
        RemoteShellDialect::Unknown => return Err(ExecEncodingError::UnknownShellDialect),
    }))
}

/// The POSIX payload encodes data using single quotes, and the program is executed only after `cd` is successfully executed.
fn encode_posix(request: &ExecRequest) -> Result<String, ExecEncodingError> {
    let mut pieces = Vec::with_capacity(request.args.len() + request.environment.len() + 2);
    if let Some(path) = &request.working_directory {
        let path = if !path.starts_with('/') && path.starts_with('-') {
            format!("./{path}")
        } else {
            path.clone()
        };
        pieces.push(format!("cd {}", quote_posix(&path)));
    }
    for (key, value) in &request.environment {
        pieces.push(format!("export {key}={}", quote_posix(value)));
    }
    let mut invocation = vec![format!("exec {}", quote_posix(&request.program))];
    invocation.extend(request.args.iter().map(|value| quote_posix(value)));
    pieces.push(invocation.join(" "));
    Ok(pieces.join(" && "))
}

/// According to Fish's original rules, the argv array and environment variables are referenced individually, without using the different handling methods proposed by POSIX for backslashes.
fn encode_fish(request: &ExecRequest) -> Result<String, ExecEncodingError> {
    let mut pieces = Vec::with_capacity(request.args.len() + request.environment.len() + 2);
    if let Some(path) = &request.working_directory {
        pieces.push(format!("cd -- {}", quote_fish(path)));
    }
    for (key, value) in &request.environment {
        pieces.push(format!("set -gx {key} {}", quote_fish(value)));
    }
    let mut invocation = vec![format!("exec {}", quote_fish(&request.program))];
    invocation.extend(request.args.iter().map(|value| quote_fish(value)));
    pieces.push(invocation.join(" "));
    Ok(pieces.join(" && "))
}

/// The PowerShell payload captures startup errors and cmdlet exceptions, while also retaining the actual exit code of the native program.
fn encode_powershell(request: &ExecRequest) -> Result<String, ExecEncodingError> {
    let mut setup = Vec::with_capacity(request.environment.len() + 1);
    for (key, value) in &request.environment {
        setup.push(format!("$env:{key} = {}", quote_powershell(value)));
    }
    if let Some(path) = &request.working_directory {
        setup.push(format!(
            "Set-Location -LiteralPath {}",
            quote_powershell(path)
        ));
    }

    let mut invocation = vec![format!("& {}", quote_powershell(&request.program))];
    invocation.extend(request.args.iter().map(|value| quote_powershell(value)));

    let mut pieces = vec![
        "$ErrorActionPreference = 'Stop'".to_owned(),
        "$PSNativeCommandUseErrorActionPreference = $false".to_owned(),
        "$__kerminalExit = 127".to_owned(),
        "$LASTEXITCODE = $null".to_owned(),
        "try {".to_owned(),
    ];
    pieces.extend(setup.into_iter().map(|statement| format!("  {statement}")));
    pieces.push(format!("  {}", invocation.join(" ")));
    pieces.push("  if ($null -ne $LASTEXITCODE) { $__kerminalExit = $LASTEXITCODE } else { $__kerminalExit = 0 }".to_owned());
    pieces.push("} catch { [Console]::Error.WriteLine($_.Exception.Message) }".to_owned());
    pieces.push("exit $__kerminalExit".to_owned());
    Ok(pieces.join("; "))
}

/// In POSIX single-quote literals, a single quote is represented as a fixed sequence of characters that includes the single quote itself.
fn quote_posix(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// In PowerShell, a double quote inside a single quote represents another single quote within the data.
fn quote_powershell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The single quote character in Fish only has escape semantics for backslashes and other single quotes. Newlines, on the other hand, remain literal as they are in UTF-8 encoding.
fn quote_fish(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

/// Set the relative directory to start with `./`, so that the POSIX shell doesn’t treat paths starting with a hyphen as CD commands.
fn normalize_posix_path(path: &str) -> String {
    if !path.starts_with('/') && path.starts_with('-') {
        format!("./{path}")
    } else {
        path.to_owned()
    }
}

/// Only ASCII shell identifiers are allowed, to prevent environment variable keys from being interpreted as assignment statements.
fn valid_environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Reject NUL characters, to ensure that structured data can be mapped to SSH command payloads without any ambiguity.
fn validate_atom(value: &str) -> Result<(), ExecEncodingError> {
    if value.contains('\0') {
        return Err(ExecEncodingError::NulByte);
    }
    Ok(())
}

/// If encoding fails, only the reason for the failure will be retained. The error message does not include any information related to commands, paths, or environment variables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecEncodingError {
    UnknownShellDialect,
    InvalidEnvironmentName,
    NulByte,
    EmptyProgram,
    OptionLikeProgram,
}
