<!-- @author kongweiguang -->

# 外部插件示例

| 示例 | 运行方式 | 发布包 |
| --- | --- | --- |
| `acme-notes` | Rust Sidecar + 原生视图 | Windows x86_64、Linux x86_64、macOS x86_64/aarch64 |
| `http-check` | Rust Sidecar + 主机类型 + 原生结果 Tab | Windows x86_64、Linux x86_64、macOS x86_64/aarch64 |

两个示例都可直接使用纯 Rust `kerminal-plugin` CLI 构建，无需任何 JavaScript 运行时。工作目录切到对应目录后运行 `kerminal-plugin build --platform <平台>`、`kerminal-plugin check`、`kerminal-plugin package`；`kerminal.http-check` 为官方保留 ID，需为每条命令加 `--official`。Sidecar 需要 Rust 工具链，四个平台必须分别构建，不得把一个平台的二进制冒充其他平台。CLI 会将 `resources/`（包含 `l10n/`、`schemas/`、`views/`）原样复制到 `.kerminal/build/` 并按协议统一校验。

插件启用后完全信任：Sidecar 以当前用户权限运行，具备完整文件、网络和进程能力。清单不声明 `network:` 或其他能力门禁，`permissions` 即使保留也只作描述。HTTP 检查由 Sidecar 直接发起网络请求。安装用户无需 Rust；修改静态视图、本地化或 Schema 时直接编辑 `resources/` 下的对应 JSON 文件。
