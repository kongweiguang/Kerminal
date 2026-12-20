// @author kongweiguang
use super::{
    macos_elevated_backup_path, macos_elevated_install_command, macos_staging_dir,
    replace_appimage_atomically, replace_appimage_atomically_with, Error,
    MACOS_ELEVATED_INSTALL_SCRIPT,
};
use std::{ffi::OsStr, fs, path::Path};

/// 确认特殊字符路径只作为 `osascript` argv 传递，并由固定脚本执行 shell 引用。
///
/// 该构造测试可在 Windows 运行；它验证参数边界与 AppleScript 引用入口，不声称 macOS 安装已实测。
#[test]
fn elevated_install_keeps_hostile_path_text_out_of_script() {
    let source = Path::new(
        "/Applications/Kerminal O'Neil \"release\"\n$(touch source-marker); && | < > *.app",
    );
    let staged =
        Path::new("/var/folders/用户/Temporary Items/Kerminal's \"staged\"\n$HOME; && | < > *.app");
    let backup =
        Path::new("/Applications/.kerminal-backup-O'Neil \"old\"\n$(touch backup-marker).app");
    let command = macos_elevated_install_command(source, staged, backup);
    let args = command.get_args().collect::<Vec<_>>();

    assert_eq!(command.get_program(), OsStr::new("osascript"));
    assert_eq!(args.len(), 6);
    assert_eq!(args[0], OsStr::new("-e"));
    assert_eq!(args[1], OsStr::new(MACOS_ELEVATED_INSTALL_SCRIPT));
    assert_eq!(args[2], OsStr::new("--"));
    assert_eq!(args[3], source.as_os_str());
    assert_eq!(args[4], staged.as_os_str());
    assert_eq!(args[5], backup.as_os_str());

    let script = MACOS_ELEVATED_INSTALL_SCRIPT;
    assert!(script.contains("on run argv"));
    assert!(script.contains("quoted form of (item 1 of argv)"));
    assert!(script.contains("quoted form of (item 2 of argv)"));
    assert!(script.contains("quoted form of (item 3 of argv)"));
    assert!(script.contains("with administrator privileges"));
    assert!(script.contains("[ ! -e "));
    assert!(script.contains("mv -f \" & quotedSource & \" \" & quotedBackup"));
    assert!(script.contains("|| { mv -f \" & quotedBackup & \" \" & quotedSource & \"; exit 1; }"));
    assert!(script.contains("&& rm -rf \" & quotedBackup"));
    assert!(!script.contains("rm -rf \" & quotedSource"));

    for path in [source, staged, backup] {
        assert!(!script.contains(path.to_str().unwrap()));
    }
}

/// 验证提权备份始终位于源 app 的父目录，并带有调用方提供的唯一后缀。
#[test]
fn elevated_backup_path_is_a_unique_sibling() {
    let source = Path::new("/Applications/Kerminal.app");
    let backup = macos_elevated_backup_path(source, "123456789").unwrap();

    assert_eq!(backup.parent(), source.parent());
    assert_ne!(backup.as_path(), source);
    assert!(backup
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("123456789"));
}

/// 验证可写时暂存目录优先建在目标父目录，避免无必要的跨卷 rename。
#[test]
fn macos_staging_prefers_the_target_parent() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("Applications");
    fs::create_dir(&parent).unwrap();

    let staging = macos_staging_dir(&parent, "packager_test").unwrap();

    assert_eq!(staging.path().parent(), Some(parent.as_path()));
}

/// 统计目标目录中是否留下 AppImage 暂存目录。
fn assert_no_appimage_staging_leftovers(parent: &Path) {
    let leftovers = fs::read_dir(parent)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".kerminal-update-")
        })
        .count();
    assert_eq!(leftovers, 0);
}

/// 验证成功替换会写入新字节、保留 Unix 权限并清理同目录暂存目录。
#[test]
fn appimage_replacement_writes_new_bytes_and_cleans_staging() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Kerminal.AppImage");
    fs::write(&target, b"old-appimage").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    }

    replace_appimage_atomically(&target, b"new-appimage").unwrap();

    assert_eq!(fs::read(&target).unwrap(), b"new-appimage");
    assert_no_appimage_staging_leftovers(root.path());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o740);
    }
}

/// 验证空父目录和不存在的目标都返回错误，而不是 panic 或创建残留目录。
#[test]
fn appimage_replacement_rejects_invalid_paths_cleanly() {
    assert!(matches!(
        replace_appimage_atomically(Path::new("Kerminal.AppImage"), b"new"),
        Err(Error::FailedToDetermineExtractPath)
    ));
    assert!(matches!(
        replace_appimage_atomically(Path::new(""), b"new"),
        Err(Error::FailedToDetermineExtractPath)
    ));

    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing.AppImage");
    assert!(matches!(
        replace_appimage_atomically(&missing, b"new"),
        Err(Error::Io(_))
    ));
    assert_no_appimage_staging_leftovers(root.path());
}

/// 注入备份阶段的权限错误，验证父目录不可写时原 AppImage 内容完整保留。
#[test]
fn appimage_backup_failure_preserves_original() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Kerminal.AppImage");
    fs::write(&target, b"original-appimage").unwrap();

    let result =
        replace_appimage_atomically_with(&target, b"new-appimage", |source, destination| {
            if source == target.as_path() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected backup failure",
                ))
            } else {
                fs::rename(source, destination)
            }
        });

    assert!(result.is_err());
    assert_eq!(fs::read(&target).unwrap(), b"original-appimage");
    assert_no_appimage_staging_leftovers(root.path());
}

/// 注入第二次 rename 失败，验证新文件未替换目标时会恢复旧 AppImage。
#[test]
fn appimage_second_rename_failure_rolls_back_original() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("Kerminal.AppImage");
    fs::write(&target, b"original-appimage").unwrap();

    let result =
        replace_appimage_atomically_with(&target, b"new-appimage", |source, destination| {
            if source.file_name() == Some(OsStr::new("new.AppImage")) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "injected replacement failure",
                ))
            } else {
                fs::rename(source, destination)
            }
        });

    assert!(result.is_err());
    assert_eq!(fs::read(&target).unwrap(), b"original-appimage");
    assert_no_appimage_staging_leftovers(root.path());
}
