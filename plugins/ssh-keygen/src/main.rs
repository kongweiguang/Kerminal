//! SSH 密钥生成器 Rust Sidecar 入口；标准输出仅承载 NDJSON 协议帧，诊断只写标准错误。
//!
//! @author kongweiguang

use std::process;

use kerminal_plugin_ssh_keygen::build_router;

/// 启动异步 Sidecar 事件循环并交由 `kerminal-plugin-sdk` 统一处理握手、心跳、取消与退出。
///
/// @author kongweiguang
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let router = match build_router() {
        Ok(router) => router,
        Err(error) => {
            eprintln!("ssh-keygen: init failed: {}", error.message);
            process::exit(1);
        }
    };
    if let Err(error) = router.run().await {
        eprintln!("ssh-keygen: runtime error: {error}");
        process::exit(1);
    }
}
