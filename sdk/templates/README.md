<!-- @author kongweiguang -->

# __PLUGIN_ID__

需要 Kerminal 随附的 `kerminal-plugin` CLI；选择 Rust Sidecar 时另需 Rust 工具链。构建、打包和安装插件均不依赖任何 JavaScript 运行时。安装插件的用户不需要开发工具。

`create` 提供纯原生模板 `native`（默认可省略 `--template`），默认生成带 Rust Sidecar 的插件；加 `--no-backend` 生成 `runtime.kind = none` 的纯声明式无后端插件。旧模板名 `webview` 和 `sidecar-rust` 已移除，CLI 会报错并提示改用 `--template native` 加可选 `--no-backend`。

Rust Sidecar 使用正式 `kerminal-plugin-sdk`。首次构建前，将 Kerminal SDK 仓库检出到本项目的 `.kerminal-sdk/`，并切换到作者确认的完整提交 SHA；该目录必须包含 `sdk/rust/Cargo.toml`。例如使用 `git clone --no-checkout <SDK仓库地址> .kerminal-sdk` 和 `git -C .kerminal-sdk checkout --detach <完整40位提交SHA>`。CLI 与 SDK 应来自同一提交，不能使用会漂移的默认分支代替固定版本。发布工作流会用 `KERMINAL_SDK_REF` 自动准备同一路径。

```powershell
kerminal-plugin build
kerminal-plugin check
kerminal-plugin dev --kerminal C:\path\to\kerminal.exe
kerminal-plugin package
```

`dev` 使用独立的临时配置根，监听源码和资源变更后重建并请求重载；构建失败保留上一份有效包。结束测试时关闭该 Kerminal 窗口。

有后端时 `src/main.rs` 是 Rust Sidecar 入口，由官方 SDK 接管握手、分帧、并发、取消和退出。声明式视图 JSON 放在 `resources/views/`，翻译放在 `resources/l10n/`，配置 Schema 放在 `resources/schemas/`；`resources/` 会在构建时原样复制到包根，不允许符号链接。Sidecar 二进制名称固定为 `kerminal-plugin-sidecar`，CLI 根据清单版本注入握手身份并构建当前平台，可用 `--platform` 指定其他已安装的目标工具链。

无后端模板不含 `src/main.rs`、`Cargo.toml` 和 Sidecar 清单字段，`runtime.kind = none`，仅通过声明式原生视图和本地化资源运行。

插件启用后即被完全信任：Sidecar 以当前用户权限运行，具备完整文件、网络和进程能力。清单里的 `permissions` 只是描述性字符串，既不限制宿主调用，也不构成进程沙箱。

构建产物为 `.kerminal/build/`，`.kplugin` 位于 `.kerminal/packages/`。将生成包交给 Kerminal 的“从文件安装”，安装后重启生效。Sidecar 可执行文件可额外运行 `kerminal-plugin conformance <exe>`；常规模式覆盖握手、身份、帧、心跳及关闭。取消和背压探针需要实现 `conformance.block` 的专用测试插件并显式加 `--fixture-mode`，不能用普通插件的常规通过代替。这些检查不代替真实界面、崩溃恢复和多平台验收。

发布前设置仓库变量 `KERMINAL_SDK_REF` 为包含 CLI 的完整 40 位提交 SHA，可选 `KERMINAL_SDK_REPOSITORY` 指定 SDK 仓库。推送与清单版本完全一致的 `v<version>` 标签会运行 `.github/workflows/release.yml`：无后端插件生成 `any` 包，Sidecar 构建 Windows x86_64、Linux x86_64、macOS x86_64/aarch64 四个资产，并逐平台运行真实 Sidecar 的常规 conformance。macOS 签名与公证所需 Secret 见工作流头部；未配置时有明确警告，不能声称可通过 Gatekeeper。工作流输出市场登记片段，插件 Release 不会自动登记市场。
