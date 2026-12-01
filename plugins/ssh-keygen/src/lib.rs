//! Kerminal SSH 密钥生成器插件核心库，供 Sidecar 二进制与集成测试共用。
//!
//! @author kongweiguang

pub mod deploy;
pub mod keygen;
pub mod service;
pub mod storage;

use kerminal_plugin_sdk::{Result, Router};

pub const PLUGIN_ID: &str = "kongweiguang.ssh-keygen";
pub const PLUGIN_VERSION: &str = match option_env!("KERMINAL_PLUGIN_VERSION") {
    Some(version) => version,
    None => "1.0.0",
};

/// 构造注册好全部视图处理器的插件路由器，供正式进程和内存管道集成测试复用。
///
/// @author kongweiguang
pub fn build_router() -> Result<Router> {
    let mut router = Router::new(PLUGIN_ID, PLUGIN_VERSION);
    service::KeygenService::new().register(&mut router)?;
    Ok(router)
}
