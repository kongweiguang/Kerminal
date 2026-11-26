//! RDPDR 路径语法和根目录预检；实际文件操作还需目录句柄约束。
//!
//! @author kongweiguang

use std::fs;

use kerminal_infrastructure::connections::rdp_embedded::cliprdr_limit::ClipboardPduLimit;
use kerminal_infrastructure::connections::rdp_embedded::rdpdr_path::{
    RelativePath, canonical_is_within_root, canonical_root, check_canonical_containment,
};

/// 目录静态通道在上游重组前拒绝超限消息，避免恶意写请求耗尽内存。
#[test]
fn rdp_rdpdr_rejects_oversized_channel_message() {
    use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
    let mut limit = ClipboardPduLimit::for_rdpdr();
    let header = ChannelPduHeader {
        length: 1024 * 1024 + 64 * 1024 + 1,
        flags: ChannelControlFlags::FLAG_FIRST,
    };
    let payload = ironrdp_core::encode_vec(&header).expect("header");
    assert!(limit.inspect(&payload).is_err());
}

/// 所有平台都按同一规则拒绝混合分隔符穿越、绝对路径和设备别名。
#[test]
fn rdp_rdpdr_rejects_traversal_rooted_and_device_paths() {
    for path in [
        "../secret",
        "a/../secret",
        "a\\..\\secret",
        "a/..\\secret",
        "/tmp/file",
        "\\\\server\\share",
        "C:\\outside",
        "a\0b",
        "a//b",
        "CON.txt",
        "LPT1",
    ] {
        assert!(RelativePath::parse(path).is_err(), "invalid path: {path:?}");
    }
    assert!(RelativePath::parse_wire("\\\\server\\share").is_err());
    assert_eq!(
        RelativePath::parse_wire("\\docs\\file.txt")
            .expect("wire path")
            .components()
            .collect::<Vec<_>>(),
        vec!["docs", "file.txt"]
    );
    assert!(
        RelativePath::parse_wire("\\")
            .expect("wire root")
            .components()
            .next()
            .is_none()
    );
}

/// 父目录和已有目标都使用规范路径判断，兄弟目录同名前缀不能被当作子目录。
#[test]
fn rdp_rdpdr_canonical_check_rejects_outside_parent_and_target() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path().join("root");
    let outside = directory.path().join("root-sibling");
    fs::create_dir_all(&root).expect("root");
    fs::create_dir_all(&outside).expect("outside");
    fs::write(root.join("inside.txt"), "inside").expect("fixture");
    let root = canonical_root(&root).expect("canonical root");
    check_canonical_containment(
        &root,
        &RelativePath::parse("inside.txt").expect("path"),
        false,
    )
    .expect("inside");
    check_canonical_containment(&root, &RelativePath::parse("new.txt").expect("path"), true)
        .expect("inside parent");
    let other = canonical_root(&outside).expect("canonical sibling");
    assert!(!canonical_is_within_root(&root, &other));
}

/// 系统允许创建目录符号链接时验证真实逃逸；否则保持路径语法与确定性的兄弟根检查。
#[test]
fn rdp_rdpdr_symlink_escape_is_rejected_when_available() {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path().join("root");
    let outside = directory.path().join("outside");
    fs::create_dir_all(&root).expect("root");
    fs::create_dir_all(&outside).expect("outside");
    fs::write(outside.join("secret.txt"), "secret").expect("fixture");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, root.join("escape"));
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(&outside, root.join("escape"));
    #[cfg(not(any(unix, windows)))]
    let linked: std::io::Result<()> = Err(std::io::Error::other("symlinks unsupported"));
    if linked.is_err() {
        return;
    }
    let root = canonical_root(&root).expect("canonical root");
    assert!(
        check_canonical_containment(
            &root,
            &RelativePath::parse("escape/secret.txt").expect("path"),
            false
        )
        .is_err()
    );
    assert!(
        check_canonical_containment(
            &root,
            &RelativePath::parse("escape/new.txt").expect("path"),
            true
        )
        .is_err()
    );
}
