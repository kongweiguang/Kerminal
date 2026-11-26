//! RDP 配置边界在应用层保持与配置文件入口一致。
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_application::connections::management::{
    RdpClientMode, RdpDisplayOptions, RdpSharedFolder,
};

/// 使用当前平台绝对路径，确保用例验证规则而非依赖特定系统盘符。
fn folder(name: &str) -> RdpSharedFolder {
    RdpSharedFolder {
        name: name.to_owned(),
        path: std::env::current_dir().expect("absolute current directory"),
        read_only: false,
    }
}

/// 缺省模式保证旧主机兼容；尺寸成对且不允许边界外的值。
#[test]
fn rdp_defaults_and_dimensions() {
    let mut options = RdpDisplayOptions::default();
    assert_eq!(options.client_mode, RdpClientMode::External);
    assert!(options.shared_folders.is_empty());
    options.width = Some(640);
    assert!(options.validate().is_err());
    options.height = Some(480);
    assert!(options.validate().is_ok());
    options.width = Some(8193);
    assert!(options.validate().is_err());
    options.width = Some(8192);
    options.height = Some(8192);
    assert!(options.validate().is_ok());
}

/// 覆盖名称、大小写冲突、路径和数量边界，避免不同保存入口产生不一致配置。
#[test]
fn rdp_shared_folder_constraints() {
    let mut options = RdpDisplayOptions {
        shared_folders: vec![folder("项目"), folder("Other")],
        ..RdpDisplayOptions::default()
    };
    assert!(options.validate().is_ok());
    for invalid in ["", "  ", "a/b", "a\\b", "a:b", "a..b", "a\nb"] {
        options.shared_folders = vec![folder(invalid)];
        assert!(options.validate().is_err(), "invalid name: {invalid:?}");
    }
    options.shared_folders = vec![folder(&"a".repeat(65))];
    assert!(options.validate().is_err());
    options.shared_folders = vec![folder("Downloads"), folder(" downloads ")];
    assert!(options.validate().is_err());
    options.shared_folders = vec![folder("valid")];
    options.shared_folders[0].path = PathBuf::from("relative");
    assert!(options.validate().is_err());
    options.shared_folders[0].path = std::env::current_dir().unwrap().join("bad\npath");
    assert!(options.validate().is_err());
    options.shared_folders = (0..16).map(|i| folder(&format!("folder-{i}"))).collect();
    assert!(options.validate().is_ok());
    options.shared_folders.push(folder("extra"));
    assert!(options.validate().is_err());
}
