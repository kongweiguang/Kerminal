//! The RDP configuration boundary maintains consistency with the configuration file entry at the application layer.
//!
//! @author kongweiguang

use std::path::PathBuf;

use kerminal_application::connections::management::{
    RdpClientMode, RdpDisplayOptions, RdpSharedFolder,
};

/// Use the absolute path of the current platform to ensure that the use case validation rules are applied, rather than relying on specific system drive letters.
fn folder(name: &str) -> RdpSharedFolder {
    RdpSharedFolder {
        name: name.to_owned(),
        path: std::env::current_dir().expect("absolute current directory"),
        read_only: false,
    }
}

/// The default mode ensures compatibility with older hosts; dimensions must be paired, and values outside the specified range are not allowed.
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

/// Avoid conflicts in naming conventions, case sensitivity, path structure, and quantity limits. This helps prevent inconsistencies in configuration across different storage entries.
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
