//! Windows 安装路径资格回归；不读取或写入真实用户注册表。
//!
//! @author kongweiguang

use super::{cleanup_stale_directory, decode_install_directory, installed_binary_matches};

/// 兼容 NSIS 实际带引号的路径，同时拒绝空值、单个引号和不完整注册值。
#[test]
fn registry_install_path_accepts_only_complete_quoting() {
    let quoted: Vec<_> = "\"C:\\Users\\User Name\\Kerminal\"\0"
        .encode_utf16()
        .collect();
    assert_eq!(
        decode_install_directory(&quoted),
        Some(std::path::PathBuf::from("C:\\Users\\User Name\\Kerminal"))
    );
    for text in ["\0", "\"\0", "\"C:\\Kerminal\0", "C:\\Kerminal\"\0"] {
        assert!(decode_install_directory(&text.encode_utf16().collect::<Vec<_>>()).is_none());
    }
}

/// 只有登记目录内的 Kerminal 主程序可更新，临时测试 EXE 与其他目录一律拒绝。
#[test]
fn executable_must_match_registered_install_directory() {
    let root = tempfile::tempdir().expect("isolated installation fixture");
    let installed = root.path().join("installed");
    let developer = root.path().join("developer");
    std::fs::create_dir_all(&installed).expect("create installed fixture");
    std::fs::create_dir_all(&developer).expect("create developer fixture");
    assert!(installed_binary_matches(
        &installed.join("kerminal.exe"),
        &installed
    ));
    assert!(!installed_binary_matches(
        &developer.join("kerminal.exe"),
        &installed
    ));
    assert!(!installed_binary_matches(
        &installed.join("other.exe"),
        &installed
    ));
    assert!(!installed_binary_matches(
        &installed.join("kerminal.exe"),
        &root.path().join("missing")
    ));
}

/// 热替换残留清理仅删除 `.stale` 下的 `.old` 常规文件，并在清空后移除 `.stale` 目录。
///
/// @author kongweiguang
#[test]
fn stale_cleanup_removes_released_old_files_and_empty_directory() {
    let root = tempfile::tempdir().expect("isolated stale cleanup fixture");
    let stale_dir = root.path().join(".stale");
    std::fs::create_dir_all(&stale_dir).expect("create .stale dir");
    let old_mcp = stale_dir.join("kerminal-mcp.exe.0.old");
    let old_plugin = stale_dir.join("kerminal-plugin.exe.1.OLD");
    std::fs::write(&old_mcp, b"old-mcp").expect("write old mcp");
    std::fs::write(&old_plugin, b"old-plugin").expect("write old plugin");

    cleanup_stale_directory(root.path());

    assert!(!old_mcp.exists());
    assert!(!old_plugin.exists());
    assert!(!stale_dir.exists());
}

/// 主程序暂存文件与其他可释放的同目录文件一并清理；锁定的 `.old` 文件跳过且不阻断清理。
///
/// @author kongweiguang
#[test]
fn stale_cleanup_removes_unlocked_main_and_skips_locked_sibling() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = tempfile::tempdir().expect("isolated stale cleanup fixture");
    let stale_dir = root.path().join(".stale");
    std::fs::create_dir_all(&stale_dir).expect("create .stale dir");
    let old_main = stale_dir.join("kerminal.exe.0.old");
    let locked_old = stale_dir.join("kerminal-mcp.exe.1.old");
    let unlocked_sibling = stale_dir.join("kerminal-plugin.exe.2.old");
    std::fs::write(&old_main, b"old-main").expect("write old main");
    std::fs::write(&locked_old, b"locked-mcp").expect("write locked mcp");
    std::fs::write(&unlocked_sibling, b"old-plugin").expect("write old plugin");
    let locked_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&locked_old)
        .expect("hold an exclusive Windows file lock");

    cleanup_stale_directory(root.path());

    assert!(!old_main.exists());
    assert!(!unlocked_sibling.exists());
    assert!(locked_old.exists());
    assert!(stale_dir.exists());
    drop(locked_file);
}

/// `.stale` 中若包含非 `.old` 文件则不误删，且非空 `.stale` 目录保留不报错。
///
/// @author kongweiguang
#[test]
fn stale_cleanup_preserves_unrelated_files_in_stale_directory() {
    let root = tempfile::tempdir().expect("isolated stale cleanup fixture");
    let stale_dir = root.path().join(".stale");
    std::fs::create_dir_all(&stale_dir).expect("create .stale dir");
    let old_file = stale_dir.join("kerminal-mcp.exe.0.old");
    let unrelated = stale_dir.join("keep.txt");
    std::fs::write(&old_file, b"old").expect("write old");
    std::fs::write(&unrelated, b"keep").expect("write keep");

    cleanup_stale_directory(root.path());

    assert!(!old_file.exists());
    assert!(unrelated.exists());
    assert!(stale_dir.exists());
}
