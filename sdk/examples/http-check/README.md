<!-- @author kongweiguang -->

# HTTP Check / HTTP 检查

官方主机类型示例，使用 Rust Sidecar。配置仅接受 `https://example.com/` 及其路径，拒绝凭据、端口、片段和重定向；测试连接执行 HTTP GET，打开连接后创建结果标签，并可在标签中重新检查或通过 `shell.openExternal` 在系统浏览器中打开受控 `https://` 地址。结果页采用零 `x-kerminal-*` 的类型化原生视图（`scroll` `appearance = "inset"` + `action_error`、`section` `appearance = "grouped"`、`keyvalue` 键值对与 `notice` 错误反馈）。同时通过 `contributes.mcp_tools` 声明 `check_endpoint` 工具，供宿主按 `plugin_kerminal_http-check_check_endpoint` 桥接并在侧边/MCP 场景下经 `mcp.call` 探测端点。每次请求有 10 秒上限，关闭标签后的迟到结果不能写回已释放实例。状态只保存地址与结果，不读取、保存或显示凭据。返回非 2xx 状态时测试连接失败。

插件启用后完全信任：Sidecar 以当前用户权限运行，具备完整文件、网络和进程能力，HTTP 请求由 Sidecar 直接发起，清单不声明也不要求任何网络权限。实际连通范围受操作系统网络机制约束，插件不宣称绕过。

开发与构建全程基于纯 Rust `kerminal-plugin` CLI，不依赖任何 JavaScript 运行时：使用 `kerminal-plugin build --platform <platform> --official` 复制 `resources/` 静态视图与资源并编译 Sidecar 二进制（构建时注入清单版本作为握手身份）；安装用户无需 Rust。若插件仅需按次执行无状态探测或 MCP 工具调用，也可在独立插件中选用 `runtime.kind = "oneshot"`（`kerminal-plugin create <id> --oneshot`）。

网络检查复用宿主同一套 `reqwest 0.12.28` + `rustls-tls`，不引入第二套 TLS 栈。桌面端到端主机类型表单与结果标签验收仍需真实窗口执行，本目录不声称已完成。
