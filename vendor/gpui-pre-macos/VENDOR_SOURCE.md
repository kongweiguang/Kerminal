<!-- @author kongweiguang -->

# Vendored source

`gpui-pre-macos` 0.3.14 is copied from the resolved Cargo registry source at
`gpui-pre-macos-0.3.14`. Its package metadata identifies the upstream Zed
snapshot as commit `f126950f9d3b62666f97437ae5d4ccac2272c4db`:

- Upstream: https://github.com/zed-industries/zed
- Crate version: `gpui-pre-macos 0.3.14`
- Upstream source commit: `f126950f9d3b62666f97437ae5d4ccac2272c4db`
- License: Apache-2.0; see `LICENSE-APACHE`

本地补丁基于 0.3.14（全面迁移至 `objc2 0.6` / `objc2-app-kit 0.3.2`）保留原平台实现，
并增加焦点绑定的 AppKit marked-text 路由（`src/ime_composition.rs`、`src/window.rs`、
`src/window/native_views.rs`）及独立状态机回归测试。
同时，`src/window.rs` 实现窗口级 visibility capability：通过 `objc2-app-kit` 的
`NSWindow::orderOut(None)` 隐藏单个窗口，通过 `NSWindow::makeKeyAndOrderFront(None)` 恢复；
调用前在锁内复制由窗口状态持有的 `native_window` 句柄，再释放锁执行 AppKit 操作，避免同步
occlusion 通知重入时死锁。最终可见状态仍由现有 visibility observer 报告，API 成功只表示请求已接受。
包元数据与依赖保持原样；manifest 仅额外声明外置状态机与 URL 队列测试目标。
AppKit 不会给任意异步回调附加来源标记，因此原生取消保护只覆盖同步 `discardMarkedText` 回调窗口
（通过 `objc2::msg_send!` 在释放 `Rc<Mutex<MacWindowState>>` 锁后调用）。
`src/platform.rs` 另将 `application:openURLs:`（`extern "C-unwind" fn`）在 GPUI 回调注册前收到的
URL 批次暂存于 `src/open_url_events.rs`，回调注册后按到达顺序各投递一次；投递前释放平台状态锁，
避免调用应用回调时同步重入。纯队列状态测试位于 `tests/open_url_events.rs`。

> 说明：本次 `0.3.14` 升级与补丁 rebase 在 Windows 环境下完成，macOS 原生编译、单测、
> 托盘隐藏/恢复、首次启动 URL 激活及 IME 原生交互尚未在 macOS 宿主实测验收。
