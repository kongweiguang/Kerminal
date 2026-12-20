// @author kongweiguang
use super::{
    current_process_identity, is_nsis_install_directory_argument, nsis_start_process_script,
    nsis_start_process_script_with_parent_wait, powershell_single_quoted, windows_process_argument,
};
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};

/// 验证命令字面量把 apostrophe 转义为 PowerShell 单引号规则，同时保留空格、分号和 Unicode。
#[test]
fn single_quoted_literal_keeps_dynamic_path_as_data() {
    let path = OsStr::new("C:\\Temp\\O'Neil; 会话\\setup.exe");

    assert_eq!(
        powershell_single_quoted(path),
        OsString::from("'C:\\Temp\\O''Neil; 会话\\setup.exe'"),
    );
}

/// 验证无法表示为 UTF-8 的 Windows UTF-16 路径单元不会因命令构造而被替换。
#[test]
fn single_quoted_literal_preserves_unpaired_utf16_units() {
    let raw_path = OsString::from_wide(&[
        b'C' as u16,
        b':' as u16,
        b'\\' as u16,
        0xD800,
        b'\\' as u16,
        b'x' as u16,
    ]);
    let mut expected = vec![b'\'' as u16];
    expected.extend(raw_path.encode_wide());
    expected.push(b'\'' as u16);

    assert_eq!(
        powershell_single_quoted(raw_path.as_os_str())
            .encode_wide()
            .collect::<Vec<_>>(),
        expected,
    );
}

/// 验证 ArgumentList 扁平化后的 Windows 命令行能恢复空格、引号、空参数和尾部反斜杠。
#[test]
fn windows_process_argument_preserves_argument_boundaries() {
    assert_eq!(windows_process_argument("/S"), "/S");
    assert_eq!(
        windows_process_argument("--directory=用户目录 with space"),
        r#""--directory=用户目录 with space""#,
    );
    assert_eq!(
        windows_process_argument(r#"quote"inside"#),
        r#""quote\"inside""#,
    );
    assert_eq!(windows_process_argument(""), r#""""#);
    assert_eq!(
        windows_process_argument(r"C:\folder with space\"),
        r#""C:\folder with space\\""#,
    );
}

/// 验证路径和每个 NSIS 参数均是独立 PowerShell 字面量，特殊字符只作为参数数据。
#[test]
fn nsis_script_quotes_path_and_each_argument() {
    let args = [
        "/S",
        "/R",
        "--directory=用户目录 with space",
        "--name=O'Neil; $env:TEMP",
    ];

    assert_eq!(
        nsis_start_process_script(OsStr::new("C:\\Temp\\setup files\\update.exe"), &args).unwrap(),
        OsString::from(
            r#"Start-Process -FilePath 'C:\Temp\setup files\update.exe' -ArgumentList @('/S', '/R', '"--directory=用户目录 with space"', '"--name=O''Neil; $env:TEMP"')"#,
        ),
    );
}

/// 验证 NSIS 安装目录开关必须保持未加双引号并作为最后一个参数。
#[test]
fn nsis_directory_switch_keeps_native_special_semantics() {
    let args = ["/S", "/R", r"/D=C:\Program Files\Kerminal"];

    assert!(is_nsis_install_directory_argument(args[2]));
    assert_eq!(
        nsis_start_process_script(OsStr::new("C:\\Temp\\update.exe"), &args).unwrap(),
        OsString::from(
            r#"Start-Process -FilePath 'C:\Temp\update.exe' -ArgumentList @('/S', '/R', '/D=C:\Program Files\Kerminal')"#,
        ),
    );
}

/// 验证非法 NSIS 安装目录参数在启动 PowerShell 前被拒绝。
#[test]
fn nsis_directory_switch_rejects_invalid_position_or_quotes() {
    assert!(nsis_start_process_script(
        OsStr::new("C:\\Temp\\update.exe"),
        &["/D=C:\\Kerminal", "/S"],
    )
    .is_err());
    assert!(nsis_start_process_script(
        OsStr::new("C:\\Temp\\update.exe"),
        &[r#"/D=C:\Program " Files"#],
    )
    .is_err());
}

/// 验证无额外安装参数时保持 SDK 的无 `ArgumentList` 调用形式。
#[test]
fn nsis_script_omits_empty_argument_array() {
    assert_eq!(
        nsis_start_process_script(OsStr::new("C:\\Temp\\update.exe"), &[]).unwrap(),
        OsString::from("Start-Process -FilePath 'C:\\Temp\\update.exe'"),
    );
}

/// 验证无父进程身份时扩展 helper 与原 helper 生成完全相同的命令。
#[test]
fn nsis_parent_wait_helper_preserves_legacy_script_when_disabled() {
    let executable = OsStr::new("C:\\Temp\\update.exe");
    let args = ["/S", "/R"];

    assert_eq!(
        nsis_start_process_script(executable, &args).unwrap(),
        nsis_start_process_script_with_parent_wait(executable, &args, None, 0).unwrap(),
    );
}

/// 验证等待块绑定 PID 和创建时间，并保留 deadline、轮询、settle sleep 及原引号规则。
#[test]
fn nsis_parent_wait_binds_identity_deadline_and_quoted_start_process() {
    let script = nsis_start_process_script_with_parent_wait(
        OsStr::new("C:\\Temp\\setup files\\update.exe"),
        &["/S", "--directory=用户目录 with space"],
        Some((4242, 133485930240000000)),
        15,
    )
    .unwrap();
    let script = script.to_string_lossy();

    assert!(script.starts_with("$kerminalDeadline = [DateTime]::UtcNow.AddSeconds(15);"));
    assert!(script.contains("Get-Process -Id 4242 -ErrorAction SilentlyContinue"));
    assert!(script.contains("$kerminalParent.StartTime.ToFileTimeUtc() -ne 133485930240000000"));
    assert!(script.contains("if ([DateTime]::UtcNow -ge $kerminalDeadline) { exit 1 }"));
    assert!(script.contains("Start-Sleep -Milliseconds 100"));
    assert!(script.contains("Start-Sleep -Milliseconds 200; Start-Process"));
    assert!(script.ends_with(
        r#"Start-Process -FilePath 'C:\Temp\setup files\update.exe' -ArgumentList @('/S', '"--directory=用户目录 with space"')"#,
    ));
}

/// 验证当前进程身份来自真实的 Windows 进程信息，而不是只构造一个测试值。
#[test]
fn current_process_identity_returns_pid_and_nonzero_creation_filetime() {
    let (pid, creation_filetime) =
        current_process_identity().expect("current process times should be available");

    assert_eq!(pid, std::process::id());
    assert!(creation_filetime > 0);
}
