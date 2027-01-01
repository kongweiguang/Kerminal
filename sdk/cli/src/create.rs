//! Template generation does not overwrite an existing repository; output is published in one shot
//! after full preparation.
//! @author kongweiguang

use std::{fs, path::Path};

use kerminal_plugin_protocol::{ManifestPolicy, parse_manifest};

use crate::Result;

const RELEASE: &str = include_str!("../../templates/release.yml");

/// Runtime backend shape selected when creating a new plugin.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CreateBackend {
    None,
    Sidecar,
    Oneshot,
}

/// Keep the legacy signature compatibility before the three-state form, delegating to the unified
/// entry that supports Oneshot.
///
/// @author kongweiguang
pub fn create(
    id: &str,
    template: &str,
    no_backend: bool,
    output: &Path,
    policy: ManifestPolicy,
) -> Result<()> {
    create_with_backend(
        id,
        template,
        if no_backend {
            CreateBackend::None
        } else {
            CreateBackend::Sidecar
        },
        output,
        policy,
    )
}

/// Validate identity via the protocol first, then stage in the same parent directory; by default
/// generate pure native views and a Rust Sidecar, with optional Oneshot or no backend.
///
/// @author kongweiguang
pub fn create_with_backend(
    id: &str,
    template: &str,
    backend: CreateBackend,
    output: &Path,
    policy: ManifestPolicy,
) -> Result<()> {
    let publisher = id
        .split_once('.')
        .map(|(publisher, _)| publisher)
        .ok_or("插件 ID 必须是 publisher.name")?;
    let (manifest, mut files): (&str, Vec<(&str, &str)>) = match template {
        "native" => (
            match backend {
                CreateBackend::None => include_str!("../../templates/native/manifest.json"),
                CreateBackend::Sidecar => {
                    include_str!("../../templates/native/manifest.sidecar.json")
                }
                CreateBackend::Oneshot => {
                    include_str!("../../templates/native/manifest.oneshot.json")
                }
            },
            vec![
                (
                    "resources/views/panel.json",
                    include_str!("../../templates/native/panel.json"),
                ),
                (
                    "resources/l10n/en.json",
                    include_str!("../../templates/native/en.json"),
                ),
            ],
        ),
        "webview" => {
            return Err(
                "WebView 模板已移除；请使用 --template native 生成 Rust Sidecar，或加 --no-backend 生成无后端插件"
                    .into(),
            );
        }
        "sidecar-rust" => {
            return Err(
                "旧模板 sidecar-rust 已移除；请使用 --template native 生成 Rust Sidecar，或加 --no-backend 生成无后端插件"
                    .into(),
            );
        }
        _ => return Err("模板只支持 native".into()),
    };
    match backend {
        CreateBackend::None => {}
        CreateBackend::Sidecar => {
            files.push((
                "src/main.rs",
                include_str!("../../templates/native/main.rs"),
            ));
            files.push((
                "Cargo.toml",
                include_str!("../../templates/native/Cargo.toml.in"),
            ));
            files.push((
                ".cargo/config.toml",
                include_str!("../../templates/native/cargo-config.toml"),
            ));
        }
        CreateBackend::Oneshot => {
            files.push((
                "src/main.rs",
                include_str!("../../templates/native/oneshot_main.rs"),
            ));
            files.push((
                "Cargo.toml",
                include_str!("../../templates/native/Cargo.oneshot.toml.in"),
            ));
            files.push((
                ".cargo/config.toml",
                include_str!("../../templates/native/cargo-config.toml"),
            ));
        }
    }
    let declaration = manifest
        .replace("__PLUGIN_ID__", id)
        .replace("__PUBLISHER__", publisher);
    parse_manifest(declaration.as_bytes(), policy)?;
    if output.exists() {
        return Err("目标目录已存在，拒绝覆盖".into());
    }
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = tempfile::tempdir_in(parent)?;
    let staged = temporary.path().join("plugin");
    fs::create_dir(&staged)?;
    write_file(&staged, "kerminal-plugin.json", &declaration)?;
    for (path, text) in files {
        write_file(&staged, path, &text.replace("__PLUGIN_ID__", id))?;
    }
    write_file(&staged, ".github/workflows/release.yml", RELEASE)?;
    write_file(
        &staged,
        "README.md",
        &include_str!("../../templates/README.md").replace("__PLUGIN_ID__", id),
    )?;
    write_file(
        &staged,
        ".gitignore",
        "# @author kongweiguang\n.kerminal/\n.kerminal-sdk/\ntarget/\n",
    )?;
    // Directory races cannot rely on a pre-exists check; safely fail when no-clobber rename is
    // unsupported.
    tempfile::TempPath::try_from_path(staged)?
        .persist_noclobber(output)
        .map_err(|error| error.error)?;
    Ok(())
}

/// Paths come only from static templates; parent directories are created in private staging and
/// never rewrite user files.
fn write_file(root: &Path, path: &str, content: &str) -> Result<()> {
    let target = root.join(path);
    fs::create_dir_all(target.parent().ok_or("模板路径缺少父目录")?)?;
    fs::write(target, content)?;
    Ok(())
}
