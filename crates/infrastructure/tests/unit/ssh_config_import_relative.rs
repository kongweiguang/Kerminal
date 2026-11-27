//! 相对 Include 使用 OpenSSH 用户目录而非自定义配置文件目录。
//! @author kongweiguang

#[cfg(unix)]
use super::{Loader, expand_include};
use super::{open_ssh_config_file, preview_blocking};
use std::fs;
use tempfile::tempdir;

/// 隔离两套目录，证明自定义配置路径不会改变相对 Include 的解析根。
#[test]
fn relative_include_uses_user_ssh_directory() {
    let root = tempdir().expect("temporary root");
    let ssh = root.path().join("ssh");
    let other = root.path().join("other");
    fs::create_dir(&ssh).expect("ssh dir");
    fs::create_dir(&other).expect("custom dir");
    fs::write(
        ssh.join("nested"),
        "Host alpha\n User alice\n HostName from-ssh.example\n",
    )
    .expect("included file");
    fs::write(
        other.join("nested"),
        "Host alpha\n User alice\n HostName wrong.example\n",
    )
    .expect("unrelated file");
    fs::write(other.join("config"), "Include nested\n").expect("config");
    let preview = preview_blocking(&other.join("config"), &ssh, &[]).expect("preview");
    assert_eq!(preview.candidates.len(), 1);
    assert_eq!(
        preview.candidates[0].entry.endpoint.host,
        "from-ssh.example"
    );
}

/// 已打开句柄必须指向根内，即使上游调用方误传了根外路径也不会读取正文。
#[test]
fn include_file_handle_is_checked_before_read() {
    let temp = tempdir().expect("temporary root");
    let root = temp.path().join("ssh");
    fs::create_dir(&root).expect("ssh dir");
    let inside = root.join("inside");
    let outside = temp.path().join("outside");
    fs::write(&inside, "Host safe\n").expect("inside");
    fs::write(&outside, "Host unsafe\n").expect("outside");
    let root = fs::canonicalize(root).expect("canonical root");
    assert!(open_ssh_config_file(&inside, Some(&root)).is_ok());
    assert!(open_ssh_config_file(&outside, Some(&root)).is_err());
}

/// 同一预览固定首次 Include 根，根目录链接被切换后也不能改读另一目录。
#[cfg(unix)]
#[test]
fn include_root_is_pinned_across_symlink_replacement() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().expect("temporary root");
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    let link = temp.path().join("ssh");
    fs::create_dir(&first).expect("first dir");
    fs::create_dir(&second).expect("second dir");
    fs::write(first.join("nested"), "Host safe\n").expect("first include");
    fs::write(second.join("nested"), "Host unsafe\n").expect("second include");
    symlink(&first, &link).expect("root link");
    let mut loader = Loader::default();
    let root = loader.include_root(&link).expect("pin root");
    fs::remove_file(&link).expect("replace root link");
    symlink(&second, &link).expect("replacement root link");
    assert_eq!(loader.include_root(&link).expect("retained root"), root);
    let paths = expand_include("nested", &link, &root).expect("expand under pinned root");
    assert_eq!(
        paths,
        vec![fs::canonicalize(first.join("nested")).expect("first path")]
    );
}

/// 规范化后文件被替换为根外链接时，句柄复核必须在读取前识别目标。
#[cfg(unix)]
#[test]
fn replaced_include_path_cannot_bypass_open_handle_check() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().expect("temporary root");
    let root = temp.path().join("ssh");
    fs::create_dir(&root).expect("ssh dir");
    let inside = root.join("inside");
    let outside = temp.path().join("outside");
    fs::write(&inside, "Host safe\n").expect("inside");
    fs::write(&outside, "Host unsafe\n").expect("outside");
    let root = fs::canonicalize(root).expect("canonical root");
    let canonical = fs::canonicalize(&inside).expect("canonical include");
    fs::remove_file(&inside).expect("replace inside file");
    symlink(&outside, &inside).expect("external symlink");
    assert!(open_ssh_config_file(&canonical, Some(&root)).is_err());
}
