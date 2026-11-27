//! 相对 Include 使用 OpenSSH 用户目录而非自定义配置文件目录。
//! @author kongweiguang

use super::preview_blocking;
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
    assert_eq!(preview.candidates[0].endpoint.host, "from-ssh.example");
}
