//! `kerminal://` user-level protocol association adapter; registration may only be triggered by an explicit action in the settings UI.  
//!
//! @author kongweiguang

use kerminal_application::{
    AppError, AppResult,
    platform::{ExternalProtocolPort, ExternalProtocolStatus},
};

/// Windows user-level protocol association implementation for the current process; macOS/Linux keep the unified interface and explicitly report unsupported.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemExternalProtocolAdapter;

impl ExternalProtocolPort for SystemExternalProtocolAdapter {
    /// Reads back only the current user's protocol state; each platform branch supplies its own result without guessing a fallback for unsupported platforms.
    ///
    /// @author kongweiguang
    fn status(&self) -> AppResult<ExternalProtocolStatus> {
        #[cfg(windows)]
        {
            windows_registry::status()
        }
        #[cfg(not(windows))]
        {
            Ok(ExternalProtocolStatus {
                supported: false,
                registered: false,
            })
        }
    }

    /// Responds only to explicit user registration and preserves conflict protection; non-Windows platforms still explicitly return unsupported.
    ///
    /// @author kongweiguang
    fn register_for_current_user(&self) -> AppResult<ExternalProtocolStatus> {
        #[cfg(windows)]
        {
            windows_registry::register_for_current_user()
        }
        #[cfg(not(windows))]
        {
            Err(AppError::unsupported(
                "kerminal:// 协议动态注册当前仅在 Windows 上支持",
            ))
        }
    }

    /// Cleans up only user associations pointing to the current executable; other platforms continue to report unsupported explicitly.
    ///
    /// @author kongweiguang
    fn unregister_for_current_user(&self) -> AppResult<ExternalProtocolStatus> {
        #[cfg(windows)]
        {
            windows_registry::unregister_for_current_user()
        }
        #[cfg(not(windows))]
        {
            Err(AppError::unsupported(
                "kerminal:// 协议动态注销当前仅在 Windows 上支持",
            ))
        }
    }
}

#[cfg(any(windows, test))]
/// Builds the ShellExecute command using Windows quoting rules; path and URI arguments remain separate arguments.
/// The Windows registration adapter is used in production; test builds retain cross-platform pure-string regression coverage.
fn protocol_command(executable: &str) -> AppResult<String> {
    if executable.trim().is_empty() || executable.contains('"') || executable.contains('\0') {
        return Err(AppError::invalid("Kerminal 可执行文件路径无效"));
    }
    Ok(format!("\"{executable}\" \"%1\""))
}

#[cfg(any(windows, test))]
/// Extracts the first fully quoted path from a registered Windows command string, rejecting anything that is not this program or has an unsafe format.
/// Non-Windows production builds do not compile this parser; test builds still validate its boundary rules.
fn command_executable(command: &str) -> Option<&str> {
    let mut chars = command.trim_start().char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }
    let end = chars.find_map(|(index, character)| (character == '"').then_some(index))?;
    let executable = &command.trim_start()[1..end];
    (!executable.is_empty()).then_some(executable)
}

#[cfg(any(windows, test))]
/// Windows path comparison ignores case and separator differences, but does not accept fuzzy matching on the executable suffix.
/// Ownership comparison is called by the Windows registration flow; pure-function tests still run on non-Windows platforms.
fn command_targets_executable(command: &str, executable: &str) -> bool {
    let Some(command_executable) = command_executable(command) else {
        return false;
    };
    normalize_windows_path(command_executable) == normalize_windows_path(executable)
}

#[cfg(any(windows, test))]
/// Normalizes plain and Win32 extended-length path prefixes, preserving full path semantics for ownership comparison.
/// This comparison serves only Windows handler ownership checks; test builds retain cross-platform validation.
fn normalize_windows_path(path: &str) -> String {
    let normalized = path.trim().replace('/', "\\");
    let normalized = normalized.strip_prefix("\\\\?\\").unwrap_or(&normalized);
    normalized.trim_end_matches('\\').to_ascii_lowercase()
}

#[cfg(windows)]
mod windows_registry {
    use std::{io, path::PathBuf, ptr};

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_QUERY_VALUE, KEY_SET_VALUE,
            REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
            RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        },
    };

    use super::*;

    const PROTOCOL_KEY: &str = "Software\\Classes\\kerminal";
    const COMMAND_KEY: &str = "Software\\Classes\\kerminal\\shell\\open\\command";
    const MAX_REGISTRY_STRING_BYTES: u32 = 32 * 1024;

    /// RAII guard closing an opened registry key so neither error returns nor normal paths leak system handles.
    struct RegistryKey(HKEY);

    impl Drop for RegistryKey {
        /// Windows registry keys are system handles; closing is centralized in Drop rather than repeated in every call branch.
        fn drop(&mut self) {
            // SAFETY: self.0 was returned non-null by open_key/write_string and is closed exactly once here.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    /// Uses only the current-user registry hive, requiring no administrator privileges and never writing HKLM machine-level associations.
    pub(super) fn status() -> AppResult<ExternalProtocolStatus> {
        let executable = current_executable()?;
        let command = read_default_string(COMMAND_KEY)?;
        let marker = read_named_string(PROTOCOL_KEY, "URL Protocol")?;
        Ok(ExternalProtocolStatus {
            supported: true,
            registered: command.as_deref().is_some_and(|value| {
                command_targets_executable(value, &executable.to_string_lossy())
            }) && marker.is_some(),
        })
    }

    /// Explicitly creates the HKCU protocol key and command key; refuses to overwrite an existing association owned by another program.
    pub(super) fn register_for_current_user() -> AppResult<ExternalProtocolStatus> {
        let executable = current_executable()?;
        let command = protocol_command(&executable.to_string_lossy())?;
        if let Some(existing) = read_default_string(COMMAND_KEY)?
            && !command_targets_executable(&existing, &executable.to_string_lossy())
        {
            return Err(AppError::conflict(
                "kerminal:// 已由其他程序处理，未覆盖原有设置",
            ));
        }

        // The command value is written last as the handler's commit marker, avoiding a callable half-registered state if the first two steps fail.
        write_string(PROTOCOL_KEY, Some("URL Protocol"), "")?;
        write_string(PROTOCOL_KEY, None, "URL:Kerminal Protocol")?;
        write_string(COMMAND_KEY, None, &command)?;
        status()
    }

    /// On explicit user unregistration, verifies command ownership before deleting the Kerminal command key and protocol marker value.
    pub(super) fn unregister_for_current_user() -> AppResult<ExternalProtocolStatus> {
        let executable = current_executable()?;
        let current_command = read_default_string(COMMAND_KEY)?;
        let Some(current_command) = current_command else {
            return status();
        };
        if !command_targets_executable(&current_command, &executable.to_string_lossy()) {
            return Err(AppError::conflict(
                "kerminal:// 已由其他程序处理，未移除原有设置",
            ));
        }

        let command_key = wide_null(COMMAND_KEY);
        // SAFETY: command_key is a valid NUL-terminated UTF-16 string and only fixed subkeys under the current-user hive are touched.
        let result = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, command_key.as_ptr()) };
        if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
            return Err(registry_error(result));
        }
        delete_value_if_present(PROTOCOL_KEY, "URL Protocol")?;
        delete_value_if_present(PROTOCOL_KEY, "")?;
        status()
    }

    /// Returns the actual executable path of the current program; aborts rather than guessing an install location when it cannot be read.
    fn current_executable() -> AppResult<PathBuf> {
        std::env::current_exe().map_err(|error| {
            AppError::infrastructure_with_source("无法确定 Kerminal 可执行文件", error)
        })
    }

    /// Opens an existing registry key for reading; distinguishes a missing key from other registry failures.
    fn open_key(path: &str, access: u32) -> AppResult<Option<RegistryKey>> {
        let path = wide_null(path);
        let mut key = ptr::null_mut();
        // SAFETY: path is a NUL-terminated UTF-16 string and key is a valid writable stack output pointer.
        let result =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key) };
        match result {
            ERROR_SUCCESS if !key.is_null() => Ok(Some(RegistryKey(key))),
            ERROR_SUCCESS => Err(AppError::infrastructure("Windows 协议设置访问失败")),
            ERROR_FILE_NOT_FOUND => Ok(None),
            other => Err(registry_error(other)),
        }
    }

    /// Queries a registry string, validates bounds, and decodes in fixed UTF-16 code-unit pairs; an incomplete trailing unit is ignored as before.
    ///
    /// @author kongweiguang
    fn read_named_string(path: &str, name: &str) -> AppResult<Option<String>> {
        let Some(key) = open_key(path, KEY_QUERY_VALUE)? else {
            return Ok(None);
        };
        let name = wide_null(name);
        let mut value_type = 0;
        let mut byte_count = 0;
        // SAFETY: key.0 is valid, name is NUL-terminated UTF-16, and a null data pointer only queries the value type and required byte count.
        let result = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut value_type,
                ptr::null_mut(),
                &mut byte_count,
            )
        };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if result != ERROR_SUCCESS && result != ERROR_MORE_DATA {
            return Err(registry_error(result));
        }
        if byte_count > MAX_REGISTRY_STRING_BYTES || !byte_count.is_multiple_of(2) {
            return Err(AppError::configuration_corrupt("Windows 协议注册信息"));
        }

        let mut bytes = vec![0_u8; byte_count as usize];
        // SAFETY: bytes has a writable length matching byte_count and is bounded by MAX_REGISTRY_STRING_BYTES.
        let result = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut value_type,
                bytes.as_mut_ptr(),
                &mut byte_count,
            )
        };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if result != ERROR_SUCCESS {
            return Err(registry_error(result));
        }
        // Re-validates after the second query in case concurrent modification changed the length to odd or the type to non-string.
        if (value_type != REG_SZ && value_type != REG_EXPAND_SZ)
            || byte_count > bytes.len() as u32
            || !byte_count.is_multiple_of(2)
        {
            return Err(AppError::configuration_corrupt("Windows 协议注册信息"));
        }

        let wide = bytes[..byte_count as usize]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_ne_bytes(*pair))
            .take_while(|unit| *unit != 0)
            .collect::<Vec<_>>();
        String::from_utf16(&wide)
            .map(Some)
            .map_err(|_| AppError::configuration_corrupt("Windows 协议注册信息"))
    }

    /// Reads the default string, sharing the same safety validation logic as named values.
    fn read_default_string(path: &str) -> AppResult<Option<String>> {
        read_named_string(path, "")
    }

    /// Writes a user-level protocol field as REG_SZ; creates parent and child keys as needed without touching the machine hive.
    fn write_string(path: &str, name: Option<&str>, value: &str) -> AppResult<()> {
        let path = wide_null(path);
        let mut key = ptr::null_mut();
        let mut _disposition = 0;
        // SAFETY: path is NUL-terminated UTF-16, the output parameter points to a valid stack variable, and only current-user hive keys are created.
        let result = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_CREATE_SUB_KEY,
                ptr::null(),
                &mut key,
                &mut _disposition,
            )
        };
        if result != ERROR_SUCCESS {
            return Err(registry_error(result));
        }
        if key.is_null() {
            return Err(AppError::infrastructure("Windows 协议设置访问失败"));
        }
        let key = RegistryKey(key);
        let value_name = name.map(wide_null);
        let value_name_ptr = value_name
            .as_ref()
            .map_or(ptr::null(), |name| name.as_ptr());
        let wide_value = value
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let byte_count = wide_value
            .len()
            .checked_mul(2)
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or_else(|| AppError::invalid("Windows 协议注册值过长"))?;
        // SAFETY: key.0 is valid, value_name_ptr is null or NUL-terminated UTF-16, and wide_value length matches byte_count exactly.
        let result = unsafe {
            RegSetValueExW(
                key.0,
                value_name_ptr,
                0,
                REG_SZ,
                wide_value.as_ptr().cast(),
                byte_count,
            )
        };
        if result != ERROR_SUCCESS {
            return Err(registry_error(result));
        }
        Ok(())
    }

    /// Deletes a single association value; treats a missing value as idempotent success and keeps the Windows reason for other errors for internal diagnostics.
    fn delete_value_if_present(path: &str, name: &str) -> AppResult<()> {
        let Some(key) = open_key(path, KEY_SET_VALUE)? else {
            return Ok(());
        };
        let name = wide_null(name);
        // SAFETY: key.0 is a valid opened registry key and name is a NUL-terminated UTF-16 string.
        let result = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
        if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
            return Err(registry_error(result));
        }
        Ok(())
    }

    /// Preserves the Win32 error code as an internal source while the public error still returns only a fixed redacted message.
    fn registry_error(code: u32) -> AppError {
        AppError::infrastructure_with_source(
            "Windows 协议设置访问失败",
            io::Error::from_raw_os_error(code as i32),
        )
    }

    /// Windows APIs require NUL-terminated UTF-16; internal constants and paths are already checked against embedded NULs at the call site.
    fn wide_null(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(test)]
#[path = "../../tests/support/platform_external_launch_unit.rs"]
mod tests;
