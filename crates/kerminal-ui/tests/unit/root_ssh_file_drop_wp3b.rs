//! 拖放选择必须区分路径插入和有目录的真实上传。
//!
//! @author kongweiguang

use super::{SshDropChoice, drop_choice, quote_dropped_paths};

/// 无 OSC 7 或传输服务时不能开始上传，但不应禁用路径插入。
///
/// @author kongweiguang
#[test]
fn drop_route_requires_directory_and_services_only_for_upload() {
    assert_eq!(drop_choice(false, false, false), SshDropChoice::Insert);
    assert_eq!(drop_choice(true, false, true), SshDropChoice::Unavailable);
    assert_eq!(drop_choice(true, true, false), SshDropChoice::Unavailable);
    assert_eq!(drop_choice(true, true, true), SshDropChoice::Upload);
}

/// 插入路径使用远端 shell 方言，拒绝未知方言和控制字符。
///
/// @author kongweiguang
#[test]
fn dropped_paths_use_remote_shell_quoting_and_reject_unsafe_input() {
    use gpui_kit::ExternalPaths;
    use kerminal_domain::connections::RemoteShellDialect;
    let mut paths = ExternalPaths(Default::default());
    paths.0.push("folder/a'b.txt".into());
    assert_eq!(
        quote_dropped_paths(&paths, RemoteShellDialect::Posix).expect("POSIX 引用"),
        "'folder/a'\\''b.txt'"
    );
    assert!(quote_dropped_paths(&paths, RemoteShellDialect::Unknown).is_err());
    paths.0.push("bad\nname".into());
    assert!(quote_dropped_paths(&paths, RemoteShellDialect::Posix).is_err());
}
