<!-- @author kongweiguang -->

<div align="center">
  <img src="resources/icons/128x128.png" width="72" height="72" alt="Kerminal 图标" />
  <h1>Kerminal</h1>
  <p><strong>Rust + GPUI 原生桌面终端与远程工作台：终端分屏、多协议连接、AI Agent / MCP 与零 WebView 插件生态合一。</strong></p>
  <p>
    <a href="https://github.com/kongweiguang/Kerminal/releases/latest">下载最新版</a> ·
    <a href="#快速开始">快速开始</a> ·
    <a href="#ai-agent-与双模-mcp">AI 与 MCP</a> ·
    <a href="#纯原生插件与扩展系统">插件扩展</a> ·
    <a href="#系统架构">系统架构</a> ·
    <a href="README.md">English</a>
  </p>
</div>

![Kerminal 深色工作台，展示半透明磨砂背景、彩色标签组、统一协议图标的主机目录、全宽单屏终端与右侧工具栏](docs/assets/readme/workbench.png)

Kerminal 是用 Rust、GPUI 和 GPUI Kit 构建的原生桌面工作台。你可以在彩色标签组、多级分屏与多窗口中并行操作本机、SSH、SFTP、嵌入式 RDP、Telnet 与串口会话；从自定义工具栏随时唤出文件传输、容器、服务器监控、tmux 与 AI Agent；也可以通过无窗口 stdio / HTTP 双模 MCP 接入外部 AI 客户端，或用纯 GPUI 原生插件扩展连接类型、视图与 MCP 工具。

<sub>Windows 原生窗口实拍，使用演示数据。</sub>

## 下载与安装

从 [GitHub Releases](https://github.com/kongweiguang/Kerminal/releases/latest) 下载对应平台的安装包：

| 平台 | 安装包 |
| --- | --- |
| Windows x64 | `.exe` 安装程序，按当前用户安装 |
| Linux x64 | `.AppImage` 或 `.deb` |
| macOS | Apple Silicon 或 Intel 版 `.dmg` |

Windows 安装程序未做 Authenticode 签名，macOS 安装包未做公证。遇到系统提示时，可先用发布页的 `SHA256SUMS.json` 核对下载文件。Linux 需要系统图形运行库，`.deb` 要求 glibc 2.35 或更高。macOS 安装与桌面交互仍待实机验收。

**macOS 首次打开提示「已损坏」。** 由于安装包未做签名与公证，将 `Kerminal.app` 拖入 `/Applications` 后，在终端清除隔离属性即可：

```bash
xattr -dr com.apple.quarantine /Applications/Kerminal.app
```

如果权限不足可在前面加 `sudo`；若在 Apple Silicon 上仍提示签名无效或闪退，可补执行 `codesign --force --deep --sign - /Applications/Kerminal.app`。

**数据根目录、升级与版本更新。** 升级前请完全退出旧版（包括托盘进程）并备份原数据目录。正式发行版默认使用 `~/.kerminal`，并随包分发 **3 个可执行文件**（`kerminal`、`kerminal-mcp`、`kerminal-plugin`）；开发版与 Beta 默认使用 `~/.kerminal-gpui`。启动时的纯当前格式根守卫会自动初始化空目录（`data_format = 4, migration_contract = 5`），不再在运行期执行旧版 0.3.x 原地格式转换。若检测到旧格式、不受支持、未来版本、损坏的标记或非空未知目录，Kerminal 绝不覆写用户原文件，而是进入受保护的原生恢复窗口，提供**备份至 `.kerminal-recovery/` 并初始化全新数据根**或**打开隔离工作区**两种安全恢复方式；可隔离的插件残留也会安全归档到 `.kerminal-recovery/`。应用同时支持后台静默更新检查与标题栏更新提示。

## 快速开始

1. **打开终端或连接主机。** 点击标题栏 `+` 打开本机 Shell；在左侧主机栏底部 `+` 新建 SSH / SFTP / 嵌入式 RDP / Telnet / 串口 / 本地主机，或从 `~/.ssh/config` 一键导入。
2. **分屏与标签组管理。** 用终端页头按钮向右或向下拆分（右键分屏按钮可为新分屏直接选择其他主机）；支持彩色标签组、分屏临时放大（Pane Zoom）以及跨窗口不断连拖拽分离。
3. **打开会话工具。** 从右侧工具栏打开文件、容器、服务器监控、tmux、端口转发、命令片段或历史录制；也可以从顶栏进入双端 SFTP 文件工作台。
4. **启用 AI 与扩展。** 在右侧 Agent 面板直接启动 Codex / Claude Code / PI Agent；在「设置 → MCP」复制无窗口 `kerminal-mcp` 配置给外部 AI 宿主，或在「设置 → 扩展」浏览和安装原生插件。

## 核心能力

### 终端与多协议连接

- **多协议原生接入。** 统一管理本机 Shell（Profile 模板）、SSH、独立 SFTP、Telnet、串口（配专用串口工具栏）与**嵌入式原生 RDP**。SSH 支持密码、私钥、SSH Agent、显式无认证登录、代理、多级跳板、辅助连接池、`known_hosts` 策略配置与 `~/.ssh/config` 导入向导。
- **嵌入式 RDP 远程桌面。** 基于 IronRDP 原生渲染，支持 MS-RDPEGFX 与硬件 H.264、双向剪贴板与文件传输、本地共享文件夹重定向（RDPDR）、画布文件拖拽、独占全屏与自动收起 HUD、独立窗口分离/重附，亦可按主机切换外部客户端。
- **高效率终端体验。** 支持彩色标签组（预设色 + HSV 自定义色）、多级分屏与分屏放大、多窗口与不断连标签分离/合并、Vi 复制模式、Quick Select（快速高亮复制路径/URL/标识）、Shell 提示符跳转与复制上一条命令输出、多行安全粘贴预览、会话录制（asciicast）、光标锚定命令提示、关键词高亮与内置预设模板一键导入、选中分屏同步广播输入、自动重连与快速打开 / 命令面板。

### 文件传输、编辑器与远端运维

- **SFTP 文件工作台与 ZMODEM。** 在右栏随当前会话浏览远程目录，或打开双端 SFTP 文件工作台跨主机传输，支持队列取消、重试、同名冲突处理与恢复记录。远端安装 `lrzsz` 后，SSH 分屏原生支持 `rz` 上传与 `sz` 下载（提示出现后按 `Enter` 打开系统选择器、`Esc` 取消，下载同名自动保留两份）。
- **内置原生编辑器。** 直接在标签页中打开并编辑本机、SFTP 与容器内的文本和代码文件。
- **一站式远端运维。** 通过 SSH 查看服务器资源与进程监控，管理 Docker、Podman 与 Compose（日志、YAML、进入容器终端、容器文件浏览），管理 tmux 会话与 SSH 端口转发（支持代理脚本）。可用能力取决于连接类型、远端环境与账号权限。

### 可定制工作台与文件化配置

- **单例「设置」工作区标签。** 设置以全高无外框标签页呈现，可与终端标签自由切换、即时预览外壳变化并自动保存。
- **六区自定义工具栏。** 支持在顶部导航栏左右、左边栏底部左右、右边栏上下共六个锚点区直接拖拽调整图标位置与显隐，并为各工具面板独立设置停靠方向（贴靠右栏、左侧、顶部、底部或自由浮窗）；空区域自动收起归还画布空间。
- **主题、配置与加密同步。** 浅色 / 深色 / 跟随系统 × 6 套应用配色（Kerminal、JetBrains、Fleet、Xcode、Claude、VS Code），独立终端色盘并支持零依赖导入 `.itermcolors` / `.toml` 主题；支持 3 档界面密度、窗口透明度、磨砂模糊与背景图材质、全平台自定义快捷键、人类可读的 TOML 配置文件、`XChaCha20-Poly1305` 加密凭据 Vault 与带写权限探测的端到端加密 Git 配置同步。详见[配置指南](crates/kerminal-storage/resources/config-guide.md)。

<details>
<summary>查看浅色外观设置与六区自定义工具栏截图</summary>

![Kerminal 浅色模式下的全新无外框设置标签页，展示四组分类导航、六套应用配色与界面密度选项](docs/assets/readme/appearance.png)

![Kerminal 设置中的工具栏管理页面，支持六区锚点拖拽布局、显隐控制与面板停靠方向设置](docs/assets/readme/toolbar.png)

</details>

## AI Agent 与双模 MCP

![Kerminal 右侧内置 AI Agent 面板停靠在终端旁，支持 Codex、Claude Code、PI Agent 与自定义 CLI](docs/assets/readme/agent.png)

### 内置 AI Agent 侧栏

- 在终端旁直接启动 **Codex**、**Claude Code**、**PI Agent** 或任意自定义 CLI 启动器，无需在多个窗口间来回切换。
- 支持历史对话显式继续、改名、归档与删除；普通切换标签页不会重绑当前 Agent 的首选终端目标。
- 可在「终端设置」中选择将 Agent 命令直接回显到绑定终端，或改由后台终端执行；内置 Codex 与 Claude Code 默认以完整权限启动。

### 双模 MCP 服务（面向外部 AI 客户端）

- **无窗口 stdio 模式（`kerminal-mcp`）。** 随安装包一起分发，**无需先打开 Kerminal 桌面窗口**即可由 Claude Code、Codex、PI Agent 等 MCP 客户端按需拉起；在「设置 → MCP」可一键复制对应客户端配置。
- **桌面 Streamable HTTP 模式。** 在「设置 → MCP」点击启动即可开启本地服务（默认 `http://127.0.0.1:37657/mcp`，自动记住开机自启偏好）；可选局域网监听模式并强制启用加密 Vault 令牌鉴权（仅建议用于可信网络）。
- **开箱即用的运行态工具族。** 连接后调用 `kerminal_help` 与 `kerminal_runtime_snapshot` 即可自发现可用能力，覆盖后台/交互式终端 PTY、SSH 命令执行、SFTP 文件读写与传输、Docker / Podman / Compose、tmux、端口转发、服务器监控、命令历史查询、配置校验与诊断，以及**外部插件桥接的 MCP 工具（`plugin_<publisher>_<name>_<tool>`）**。操作审批与权限边界由 MCP 客户端宿主管理。见 [MCP 工具目录](crates/kerminal-mcp/resources/tool_catalog.json)。

## 纯原生插件与扩展系统

![Kerminal 扩展市场页面，基于纯 GPUI 原生视图展示官方目录插件、详情、版本与一键安装](docs/assets/readme/extensions.png)

Kerminal 内置**零 WebView 的纯 GPUI 原生插件系统**，让扩展与主应用共享同一套主题、色板、密度与键盘交互：

- **纯原生视图渲染。** 插件界面由强类型原生视图描述（分组、列表、键值对、复制列表、表单、下拉选择、二维码、标签页等）直接经 GPUI 绘制，不依赖内嵌浏览器内核。
- **多形态隔离运行。** 支持静态声明（`None`）、常驻子进程（`Sidecar`，双向 JSON-RPC）与按需拉起并即时回收进程树的 `Oneshot` 运行态，由 `ProcessSupervisor` 统一监管生命周期与有序退出。
- **丰富的扩展能力：**
  - **自定义主机与连接类型**：实现 `host.test` / `host.open`，可打开插件原生标签页，或返回受控本地终端打开意图；
  - **原生界面扩展**：向工具栏/侧栏、工作区标签页、设置页面及命令面板/快捷键注册入口；
  - **AI / MCP 工具桥接**：通过 `contributes.mcp_tools` 声明工具与 JSON Schema，自动以 `plugin_<publisher>_<name>_<tool>` 暴露给桌面 HTTP 与无窗口 stdio MCP 客户端；
  - **开放 Host API**：提供 `workspace.context`、插件归属 `terminal.*`、`ssh.exec`、`sftp.*`、`port_forward.*`、`state.*` 与受控 `shell.openExternal`。
- **内置扩展市场与纯 Rust SDK。** 在「设置 → 扩展」可直接搜索、安装、更新、卸载官方或自定义 JSON 商店源中的插件，或从本地安装包导入（安装与启停后重启生效；Sidecar 与 Oneshot 以当前用户权限运行，请仅启用信任的插件）。开发者可使用纯 Rust 的 `kerminal-plugin` CLI（`create` / `build` / `check` / `package`）零 JS 运行时开发跨平台插件。见[插件目录](https://github.com/kongweiguang/Kerminal-Plugins)与[插件开发示例](sdk/examples/README.md)。

## 系统架构

![Kerminal 系统架构总览，展示 14 个垂直子系统 Rust crate 的模块化单体分层、双薄组合根、插件隔离与本地数据根边界](docs/assets/readme/architecture.svg)

Kerminal 采用按垂直业务子系统组织的 Rust 模块化单体架构（14 个统一 `kerminal-*` 命名的产品 crate + `xtask` + 3 个插件 SDK crate），分发 `kerminal`、`kerminal-mcp`、`kerminal-plugin` 三个二进制：`kerminal-desktop`（桌面 GUI）与 `kerminal-mcp-bin`（独立无头 stdio，零 GPUI/UI/RDP/Agent/Platform 依赖）作为薄组合根负责单实例、纯当前格式根守卫（`.kerminal-recovery/` 备份初始化 / 隔离工作区）与共享运行时装配；`kerminal-ui` 与 `kerminal-mcp`（桌面 Streamable HTTP `:37657` 与独立无头 stdio）保持纯外层交互壳，统一通过 `kerminal-core` 编排用例且零直连后端子系统与重 IO 依赖。后端能力按垂直业务域拆分为 `kerminal-storage`、`kerminal-session`、`kerminal-files`、`kerminal-ops`、`kerminal-plugin-host`、`kerminal-platform`、`kerminal-rdp` 与 `kerminal-agent`。在热路径上，`kerminal-session` 通过无锁 `ArcSwapOption<PublishedFrame>` 原子槽位配合 8ms 节拍合批发布不可变终端帧；`kerminal-ui` 通过独立 `TerminalPaneView` 与零分配 `RowLayoutCache` 隔离单窗格重绘、光标闪烁与视觉响铃，对大规模主机树与文件浏览器提供 O(visible) 缓存虚拟化，并直接从 `kerminal-storage` 的 `ConfigurationIndex` 零克隆读取预排序的 `Arc<HostCatalogSnapshot>`。`kerminal-terminal` 为零 workspace 依赖、零 I/O 的纯终端引擎，分别维护桌面渲染与 MCP 消费双快照。外部插件由 `kerminal-plugin-host` 的 `ProcessSupervisor` 以 Sidecar / Oneshot 子进程经双向 JSON-RPC 隔离运行（`plugins/state.toml` 纯 schema 3）；本地 TOML 配置、`kerminal-ops` 精简 4 表 SQLite WAL v4 数据库（`command_history`、`command_suggestion_feedback`、`snippet_preferences`、`snippet_usage_receipts`，驱动接受提升/忽略降权的建议反馈闭环）与 `XChaCha20-Poly1305` 加密 Vault 共用根目录 `.storage.lock` 互斥锁。

## 从源码运行

安装仓库锁定的 Rust 工具链与对应平台的系统构建依赖，见 [Rust 工具链](rust-toolchain.toml)与[构建依赖](.github/workflows/gpui-release.yml)：

```bash
git clone https://github.com/kongweiguang/Kerminal.git
cd Kerminal
cargo xtask run
```

正式发行版默认使用 `~/.kerminal`，源码运行默认使用 `~/.kerminal-gpui`。可通过环境变量 `KERMINAL_CONFIG_ROOT` 指定独立数据目录；运行 `cargo xtask smoke` 可使用隔离数据目录执行原生启动检查，运行 `cargo xtask ci` 可执行完整架构、格式、检查、Clippy 与测试门禁。

## 开源协议

Kerminal 使用 **GPL-3.0-or-later** 协议开源。[许可证](LICENSE) · [第三方声明](THIRD_PARTY_NOTICES.md) · [隐私政策](PRIVACY.md)
