<!-- @author kongweiguang -->

# Workspace Notes / 工作区笔记

Rust Sidecar 示例：侧栏通过类型化 `scroll`（`appearance = "inset"`）、`section`（`appearance = "grouped"`）与 `keyvalue`（`copyable = true`）展示已保存内容，中央标签编辑笔记，设置页提供预览选项，`Ctrl+Alt+N` 检查 `example.com`，并通过 `contributes.mcp_tools` 暴露 `read_note`（经宿主 `mcp.call` 读取当前已保存笔记）。保存的内容存入插件状态；标签快照优先恢复当前实例草稿。静态界面定义位于 `resources/views/`，全程使用零 `x-kerminal-*` 的类型化原生视图字段。

插件启用后完全信任：Sidecar 以当前用户权限运行，具备完整文件、网络和进程能力；清单不再承担能力门禁，通知、状态、设置、视图补丁与剪贴板均由 Sidecar 直接调用宿主 JSON-RPC API 完成。

开发与构建全程基于纯 Rust `kerminal-plugin` CLI，不依赖任何 JavaScript 运行时：使用 `kerminal-plugin build --platform <platform>` 复制 `resources/` 静态视图与资源并编译 Sidecar 二进制（构建时注入清单版本作为握手身份）；安装用户无需 Rust。示例不声明 `network:example.com`，也不要求任何联网权限：网络检查由 Sidecar 直接完成，实际连通范围受操作系统网络机制约束，插件不宣称绕过。

宿主需要实现插件状态 API、设置读取、`view.update` 侧栏补丁、`mcp.call` 工具路由以及原生标签草稿恢复；宿主原生界面负责脏字段保护。本示例不声称桌面端到端验收通过。
