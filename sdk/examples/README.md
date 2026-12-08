<!-- @author kongweiguang -->

# 外部插件示例

| 示例 | 运行方式 | 演示能力 | 发布包 |
| --- | --- | --- | --- |
| `acme-notes` | Rust Sidecar + 原生视图 | 侧栏/标签/设置视图、`KeyValue` 与类型化 `appearance`、命令快捷键、`state.*` 与 `contributes.mcp_tools`（`read_note`） | Windows x86_64、Linux x86_64、macOS x86_64/aarch64 |
| `http-check` | Rust Sidecar + 主机类型 + 原生结果 Tab | `host.test`/`host.open`、类型化 `KeyValue`/`action_error` 视图、`shell.openExternal` 安全外链与 `contributes.mcp_tools`（`check_endpoint`） | Windows x86_64、Linux x86_64、macOS x86_64/aarch64 |

两个示例都可直接使用纯 Rust `kerminal-plugin` CLI 构建，无需任何 JavaScript 运行时，界面完全由 Kerminal 纯 GPUI 原生视图渲染（不使用 WebView，也不包含 `x-kerminal-*` 扩展字段）。工作目录切到对应目录后运行 `kerminal-plugin build --platform <平台>`、`kerminal-plugin check`、`kerminal-plugin package`；`kerminal.http-check` 为官方保留 ID，需为每条命令加 `--official`。二进制后端需要 Rust 工具链，四个平台必须分别构建，不得把一个平台的二进制冒充其他平台。CLI 会将 `resources/`（包含 `l10n/`、`schemas/`、`views/`）原样复制到 `.kerminal/build/` 并按协议统一校验。

除常驻 `Sidecar` 外，Kerminal 协议与 `kerminal-plugin` CLI 同样支持按请求拉起并即时回收的 `Oneshot` 运行形态（可通过 `kerminal-plugin create <id> --oneshot` 生成带 `contributes.mcp_tools` 的独立 Oneshot 脚手架项目）；以及在 `host.open` 中返回受控本地 `Terminal` 打开意图、通过 `contributes.mcp_tools` 将插件工具经 `plugin_<publisher>_<name>_<tool>` 暴露给外部 Agent。

插件启用后完全信任：Sidecar 与 Oneshot 均以当前用户权限运行，具备完整文件、网络和进程能力。清单不声明 `network:` 或其他能力门禁，`permissions` 即使保留也只作描述。HTTP 检查由插件自身直接发起网络请求。安装用户无需 Rust；修改静态视图、本地化或 Schema 时直接编辑 `resources/` 下的对应 JSON 文件。
