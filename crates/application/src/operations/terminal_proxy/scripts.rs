//! Generates an executable script for the proxy environment, which can be restored under certain conditions during the current interaction.
//!
//! @author kongweiguang

use kerminal_domain::connections::RemoteShellDialect;

use crate::{AppError, AppResult};

use super::ProxyScripts;

const MAX_PROXY_URL_BYTES: usize = 2_048;
const PROXY_VARIABLES: [(&str, &str); 4] = [
    ("ALL_PROXY", "ALL_PROXY_UPPER"),
    ("all_proxy", "ALL_PROXY_LOWER"),
    ("NO_PROXY", "NO_PROXY_UPPER"),
    ("no_proxy", "NO_PROXY_LOWER"),
];

/// Verify the generated boundaries, and create a reversible script based on the detected shell dialects.
pub(super) fn build_scripts(
    proxy_url: &str,
    dialect: RemoteShellDialect,
    token: &str,
) -> AppResult<ProxyScripts> {
    if proxy_url.is_empty()
        || proxy_url.len() > MAX_PROXY_URL_BYTES
        || proxy_url.chars().any(char::is_control)
        || token.is_empty()
        || !token.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(AppError::invalid("SOCKS 代理脚本输入无效"));
    }
    let (apply_script, restore_script) = match dialect {
        RemoteShellDialect::Posix => build_posix(proxy_url, token),
        RemoteShellDialect::Fish => build_fish(proxy_url, token),
        RemoteShellDialect::PowerShell => build_powershell(proxy_url, token),
        RemoteShellDialect::Unknown => {
            return Err(AppError::capability_not_supported(
                "proxy shell dialect is unknown",
            ));
        }
    };
    Ok(ProxyScripts {
        apply_script,
        restore_script,
    })
}

/// POSIX scripts retain their original values within the current shell scope. Variables are only restored to their previous state when they are still equal to their current values.
fn build_posix(proxy_url: &str, token: &str) -> (String, String) {
    let prefix = format!("__KERMINAL_PROXY_{token}");
    let quoted_proxy = posix_quote(proxy_url);
    let mut apply = String::new();
    let mut restore = String::new();
    for (variable, label) in PROXY_VARIABLES {
        let name = format!("{prefix}_{label}");
        apply.push_str(&format!(
            "{name}_SET=${{{variable}+x}}; {name}_VALUE=${{{variable}-}}; "
        ));
    }
    apply.push_str(&format!("{prefix}_ACTIVE={}; ", posix_quote(token)));
    for variable in ["ALL_PROXY", "all_proxy"] {
        apply.push_str(&format!("{variable}={quoted_proxy}; export {variable}; "));
    }
    apply.push_str(&format!("{prefix}_APPLIED={}; :", posix_quote(token)));

    restore.push_str(&format!(
        "if [ \"${{{prefix}_ACTIVE-}}\" = {} ]; then ",
        posix_quote(token)
    ));
    restore.push_str(&format!("{prefix}_RESTORE=full; "));
    for (variable, label) in PROXY_VARIABLES {
        if matches!(variable, "ALL_PROXY" | "all_proxy") {
            let name = format!("{prefix}_{label}");
            restore.push_str(&format!(
                "if [ \"${{{variable}-}}\" = {quoted_proxy} ]; then \
                 if [ \"${{{name}_SET-}}\" = x ]; then {variable}=\"${{{name}_VALUE-}}\"; export {variable}; \
                 else unset {variable}; fi; \
                 else {prefix}_RESTORE=partial; fi; "
            ));
        }
    }
    restore.push_str(&format!(
        "{prefix}_RESTORE_RESULT=\"${{{prefix}_RESTORE}}\"; \
         unset {prefix}_ACTIVE {prefix}_APPLIED {prefix}_RESTORE "
    ));
    for (_, label) in PROXY_VARIABLES {
        restore.push_str(&format!(" {prefix}_{label}_SET {prefix}_{label}_VALUE"));
    }
    restore.push_str("; fi");
    (apply, restore)
}

/// Fish uses the native set/test syntax, avoiding the use of POSIX parameter expansion as part of Fish’s syntax.
fn build_fish(proxy_url: &str, token: &str) -> (String, String) {
    let prefix = format!("__KERMINAL_PROXY_{token}");
    let quoted_proxy = fish_quote(proxy_url);
    let mut apply = String::new();
    let mut restore = String::new();
    for (variable, label) in PROXY_VARIABLES {
        let name = format!("{prefix}_{label}");
        apply.push_str(&format!(
            "if set -q {variable}; set -g {name}_SET 1; set -g {name}_VALUE \"${variable}\"; \
             else; set -g {name}_SET 0; set -g {name}_VALUE ''; end; "
        ));
    }
    apply.push_str(&format!("set -g {prefix}_ACTIVE {}; ", fish_quote(token)));
    for variable in ["ALL_PROXY", "all_proxy"] {
        apply.push_str(&format!("set -gx {variable} {quoted_proxy}; "));
    }
    apply.push_str(&format!(
        "set -g {prefix}_APPLIED {}; true",
        fish_quote(token)
    ));

    restore.push_str(&format!(
        "if test \"${prefix}_ACTIVE\" = {}; ",
        fish_quote(token)
    ));
    restore.push_str(&format!("set -g {prefix}_RESTORE full; "));
    for (variable, label) in PROXY_VARIABLES {
        if matches!(variable, "ALL_PROXY" | "all_proxy") {
            let name = format!("{prefix}_{label}");
            restore.push_str(&format!(
                "if test \"${variable}\" = {quoted_proxy}; \
                 if test \"${name}_SET\" = 1; set -gx {variable} \"${name}_VALUE\"; \
                 else; set -e {variable}; end; \
                 else; set -g {prefix}_RESTORE partial; end; "
            ));
        }
    }
    restore.push_str(&format!(
        "set -g {prefix}_RESTORE_RESULT \"${prefix}_RESTORE\"; \
         set -e {prefix}_ACTIVE {prefix}_APPLIED {prefix}_RESTORE "
    ));
    for (_, label) in PROXY_VARIABLES {
        restore.push_str(&format!(" {prefix}_{label}_SET {prefix}_{label}_VALUE"));
    }
    restore.push_str("; end");
    (apply, restore)
}

/// PowerShell supports both case-sensitive and case-insensitive environment variables in Windows, as well as in Unix environments.
fn build_powershell(proxy_url: &str, token: &str) -> (String, String) {
    let prefix = format!("__KERMINAL_PROXY_{token}");
    let quoted_proxy = powershell_quote(proxy_url);
    let mut apply = String::new();
    let mut restore = String::new();
    for (variable, label) in PROXY_VARIABLES {
        let name = format!("{prefix}_{label}");
        apply.push_str(&format!(
            "$global:{name}_SET = Test-Path Env:{variable}; $global:{name}_VALUE = $env:{variable}; "
        ));
    }
    apply.push_str(&format!(
        "$global:{prefix}_ACTIVE = {}; ",
        powershell_quote(token)
    ));
    apply.push_str(&format!(
        "if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {{ \
         $env:ALL_PROXY = {quoted_proxy} \
         }} else {{ $env:ALL_PROXY = {quoted_proxy}; $env:all_proxy = {quoted_proxy} }}; "
    ));
    apply.push_str(&format!(
        "$global:{prefix}_APPLIED = {}; $null = $true",
        powershell_quote(token)
    ));

    restore.push_str(&format!(
        "if ($global:{prefix}_ACTIVE -ceq {}) {{ ",
        powershell_quote(token)
    ));
    restore.push_str(&format!("$global:{prefix}_RESTORE = 'full'; "));
    restore.push_str(&format!(
        "if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {{ \
         if ($env:ALL_PROXY -ceq {quoted_proxy}) {{ \
           if ($global:{prefix}_ALL_PROXY_UPPER_SET) {{ $env:ALL_PROXY = $global:{prefix}_ALL_PROXY_UPPER_VALUE }} \
           else {{ Remove-Item Env:ALL_PROXY -ErrorAction SilentlyContinue }} \
         }} else {{ $global:{prefix}_RESTORE = 'partial' }} \
         }} else {{ "
    ));
    for (variable, label) in PROXY_VARIABLES {
        if matches!(variable, "ALL_PROXY" | "all_proxy") {
            let name = format!("{prefix}_{label}");
            restore.push_str(&format!(
                "if ($env:{variable} -ceq {quoted_proxy}) {{ \
                 if ($global:{name}_SET) {{ $env:{variable} = $global:{name}_VALUE }} \
                 else {{ Remove-Item Env:{variable} -ErrorAction SilentlyContinue }} \
                 }} else {{ $global:{prefix}_RESTORE = 'partial' }}; "
            ));
        }
    }
    restore.push_str(&format!(
        "}}; $global:{prefix}_RESTORE_RESULT = $global:{prefix}_RESTORE; \
         Remove-Variable -Scope Global -Name '{prefix}_ACTIVE','{prefix}_APPLIED','{prefix}_RESTORE' -ErrorAction SilentlyContinue; "
    ));
    for (_, label) in PROXY_VARIABLES {
        restore.push_str(&format!(
            "Remove-Variable -Scope Global -Name '{prefix}_{label}_SET','{prefix}_{label}_VALUE' -ErrorAction SilentlyContinue; "
        ));
    }
    restore.push_str("}; $null = $true");
    (apply, restore)
}

/// The POSIX single quote character is used as a escape character, ensuring that the proxy URL content does not become part of the additional shell syntax.
fn posix_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The Fish single-quote rule allows backslashes and quotes to be used as literal values.
fn fish_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// In PowerShell, single quotes are denoted by a pair of single quotes. URLs are excluded from being parsed as part of an expression.
fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
