// @author kongweiguang

use std::env;

/// Pin the same resource target for GPUI and Windows Shell so dev windows keep their icon; add stack budget only for the MSVC main window.
fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" {
        // GPUI on Windows always reads icon resource 1 from the current module; dev launches must also carry this resource.
        println!("cargo:rerun-if-changed=kerminal.rc");
        println!("cargo:rerun-if-changed=../../resources/icons/icon.ico");
        embed_resource::compile_for("kerminal.rc", ["kerminal"], embed_resource::NONE)
            .manifest_required()
            .expect("Windows 应用图标资源编译失败");
    }

    if target_os == "windows" && target_env == "msvc" {
        // Windows default reserve is 1 MiB; a complex first-frame render tree may exceed that budget.
        // Zed's Windows build also uses 8 MiB:
        // https://github.com/zed-industries/zed/blob/main/crates/zed/build.rs
        println!("cargo:rustc-link-arg-bin=kerminal=/STACK:8388608");
    }
}
