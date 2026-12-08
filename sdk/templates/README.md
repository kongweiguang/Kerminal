<!-- @author kongweiguang -->

# __PLUGIN_ID__

需要 Kerminal 随附的 `kerminal-plugin` CLI；选择 Rust Sidecar 或 Oneshot 运行态时另需 Rust 工具链。构建、打包和安装插件均不依赖任何 JavaScript 运行时，界面完全由 Kerminal 的纯 GPUI 原生渲染器呈现。安装插件的用户不需要开发工具。

`create` 提供纯原生模板 `native`（默认可省略 `--template`）：
- 默认生成带常驻 Rust Sidecar 的插件（`runtime.kind = "sidecar"`）；
- 加 `--oneshot` 生成按次拉起的一次性 Rust Oneshot 插件（`runtime.kind = "oneshot"`，支持可选 `timeout_ms` 与 `contributes.mcp_tools` 示例）；
- 加 `--no-backend` 生成纯声明式无后端插件（`runtime.kind = "none"`）；
- 旧模板名 `webview` 和 `sidecar-rust` 已移除，CLI 会报错并提示改用 `--template native` 搭配可选 `--oneshot` / `--no-backend`。

Rust Sidecar 使用正式 `kerminal-plugin-sdk`。首次构建前，将 Kerminal SDK 仓库完整工作树检出到本项目的 `.kerminal-sdk/`，并切换到作者确认的完整提交 SHA；该目录必须同时包含根目录 `Cargo.toml`、工作区成员目录及 `sdk/rust/Cargo.toml`（不要仅使用稀疏检出只拉取 `sdk/`，因为 `sdk/rust` 与 `sdk/protocol` 通过 `*.workspace = true` 继承 `.kerminal-sdk/Cargo.toml` 的工作区配置）。例如使用 `git clone --no-checkout <SDK仓库地址> .kerminal-sdk` 和 `git -C .kerminal-sdk checkout --detach <完整40位提交SHA>`（不配置稀疏检出规则时，`checkout` 会完整检出仓库工作树）。模板生成的 `Cargo.toml` 已声明 `[workspace] exclude = [".kerminal-sdk"]`，避免插件工作区与 `.kerminal-sdk/` 冲突。CLI 与 SDK 应来自同一提交，不能使用会漂移的默认分支代替固定版本。发布工作流会用 `KERMINAL_SDK_REF` 自动准备同一路径。Oneshot 模板直接通过标准输入输出处理单次 JSON-RPC 2.0 往返，不依赖常驻 `initialize` 握手。

```powershell
kerminal-plugin build
kerminal-plugin check
kerminal-plugin dev --kerminal C:\path\to\kerminal.exe
kerminal-plugin package
```

`dev` 使用独立的临时配置根，监听源码和资源变更后重建并请求重载；构建失败保留上一份有效包。结束测试时关闭该 Kerminal 窗口。

有后端时 `src/main.rs` 是插件运行入口：
- **Sidecar**：二进制名称固定为 `kerminal-plugin-sidecar`，由 `kerminal-plugin-sdk` 接管 `initialize` 握手、分帧、并发、取消和 `shutdown`。
- **Oneshot**：二进制名称固定为 `kerminal-plugin-oneshot`（亦兼容 `kerminal-plugin-sidecar`），宿主每次请求拉起新进程、直接发送业务请求（如 `mcp.call`、`host.test`、`host.open`、`view.open`、`view.action` 等），往返期间仍可反向调用宿主 API（`p:` 前缀请求），完成后立即回收进程树；单次超时 `timeout_ms` 可配置范围为 `100..=300000` 毫秒（默认 `30000`）。

声明式视图 JSON 放在 `resources/views/`，使用类型化节点与结构化字段（如 `keyvalue`、`appearance`、`action_error`、`on_change`、`select_options`、`requires_text` 等；已结构化的 `x-kerminal-*` 扩展会被协议校验拒绝）。翻译放在 `resources/l10n/`，配置 Schema 放在 `resources/schemas/`；`resources/` 会在构建时原样复制到包根，不允许符号链接。CLI 会根据清单版本注入握手身份并构建当前平台，可用 `--platform` 指定其他已安装的目标工具链。

插件还可通过 `contributes.mcp_tools` 声明面向外部 Agent 的 MCP 工具（如 `ping`），由宿主按 `plugin_<publisher>_<name>_<tool>` 命名空间校验 `input_schema` 并经 `mcp.call` 路由到 Sidecar 或 Oneshot；`host.open` 除返回内容标签 `{tab, state}` 外，也可返回经过安全校验与防凭据检查的受控本地 `Terminal` 打开意图；`shell.openExternal` 支持在桌面与无窗口/Oneshot 场景下安全打开无内嵌凭据的 `https://` 链接。

无后端模板不含 `src/main.rs`、`Cargo.toml` 和二进制清单字段，`runtime.kind = "none"`，仅通过声明式原生视图和本地化资源运行。

插件启用后即被完全信任：Sidecar / Oneshot 以当前用户权限运行，具备完整文件、网络和进程能力。清单里的 `permissions` 只是描述性字符串，既不限制宿主调用，也不构成进程沙箱。

构建产物为 `.kerminal/build/`，`.kplugin` 位于 `.kerminal/packages/`。将生成包交给 Kerminal 的“从文件安装”，安装后重启生效。Sidecar 可执行文件可运行 `kerminal-plugin conformance <exe>` 检验握手、身份、帧、心跳及关闭（取消和背压探针需专用测试插件加 `--fixture-mode`）；Oneshot 可执行文件可在项目目录运行 `kerminal-plugin conformance <exe>`（或加 `--oneshot`）检验单次 JSON-RPC 往返与洁净退出。这些检查不代替真实界面、崩溃恢复和多平台验收。

发布前设置仓库变量 `KERMINAL_SDK_REF` 为包含 CLI 的完整 40 位提交 SHA，可选 `KERMINAL_SDK_REPOSITORY` 指定 SDK 仓库。推送与清单版本完全一致的 `v<version>` 标签会运行 `.github/workflows/release.yml`：无后端插件生成 `any` 包，Sidecar 与 Oneshot 分别构建 Windows x86_64、Linux x86_64、macOS x86_64/aarch64 四个资产，并逐平台运行真实可执行文件的 conformance。macOS 签名与公证所需 Secret 见工作流头部；未配置时有明确警告，不能声称可通过 Gatekeeper。工作流输出市场登记片段，插件 Release 不会自动登记市场。
