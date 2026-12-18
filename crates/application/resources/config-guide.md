<!-- @author kongweiguang -->

# Kerminal 文件化配置规则

长期设置和用户维护清单位于 Kerminal 配置根目录，默认是 `~/.kerminal`；开发运行可用 `KERMINAL_CONFIG_ROOT` 指定隔离目录。修改前确认目标文件、schema 和关联项，不按文件名猜字段。

## 文件与关联

| 路径 | 用途及关联 |
| --- | --- |
| `settings.toml` | 界面、终端行为与工具偏好；未知字段和注释应保留。 |
| `profiles/<id>.toml` | 无分组的本地终端启动模板及默认项；`id` 必须等于文件名 stem。 |
| `hosts/groups.toml` | 分组名和排序；分组 `id` 被本地或远程 host 的 `group_id` 引用。 |
| `hosts/<id>.toml` | 本地主机以及 SSH、SFTP、Telnet、串口或 RDP 连接资料；当前 schema 为 3，必须声明 `protocol`。 |
| `snippets/<id>.toml` | 可复用的单条命令、变量和使用范围。 |
| `workflows/<id>.toml` | 有序的多步命令；步骤 ID 在文件内唯一，`sort_order` 必须严格递增。 |
| `workspace/session.json` | 工作区 Tab、Pane 和布局恢复数据；应用管理，直接编辑前先备份。 |
| `data/command.sqlite` | 命令历史与索引，由应用管理；不要直接替换或编辑。 |
| `data/port-forwards/definitions.json` | 应用管理的转发定义，schema 为 1；不保存 PID、监听器或自动启动状态，不通过 MCP CRUD 编辑。 |
| `data/transfer-recovery.json` | 应用管理的传输恢复事实，`schemaVersion` 为 1；不是待重放任务清单，不手改状态或清理所有权。 |
| `secrets/vault.toml` | 加密凭据正文；由凭据流程维护，端到端加密同步按单条凭据 ID 自动合并。 |
| `secrets/vault-key.toml` | 本机解密密钥，绝不以明文同步、也不复制到聊天和日志；跨设备同步时经同步口令信封加密包裹传输。 |
| `sync/` | 本机同步连接配置、状态基线与备份；仅限本机维护，不参与跨设备同步。 |

普通 TOML 文件使用 `schema_version = 1`；`hosts/*.toml` 使用 `schema_version = 3` 并显式写 `protocol`。当前 schema 不匹配或字段损坏时，应用保留原件并进入只读恢复；validator 不会自动迁移或修复文件。0.4 以前的 host 格式只通过一次性迁移转换，普通读取不会猜测旧字段或补默认值。

## Settings

`themeMode` 和 `interfaceDensity` 是顶层外观选项；界面配色、语言、背景开关、背景适配方式、背景图片路径、透明度与窗口背景效果（`windowBackdrop`）统一放在 `[appearance]` 下。`windowOpacity` 范围为 `35`–`100`；低于 `100` 时窗口进入系统透明合成，由 `windowBackdrop` 控制背景效果，可为 `blurred`（默认，磨砂模糊）或 `transparent`（纯透明），等于 `100` 时始终使用原生不透明窗口。`[terminal]` 保存字体、光标、色盘与滚屏缓冲。设置中暂未识别的扩展键由原文仓储保留。

`[appearance].colorScheme` 是应用界面配色，可为 `kerminal`、`jetbrains`、`fleet`、`xcode`、`claude`、`vscode`，缺省为 `kerminal`；未知值属于无效配置。每套配色都提供浅色和深色，`themeMode` 为 `dark`、`light` 或 `system`，`system` 按系统明暗外观选择当前应用配色的对应版本。终端使用独立的 `[terminal].colorScheme` 主题标识，并按实际应用明暗选择该主题的浅色或深色色盘；修改应用配色不会改变终端主题。旧的 `lightColorScheme`、`darkColorScheme` 字段保留兼容，界面选择终端主题时会同步更新两个旧字段。旧终端配置缺少 `colorScheme` 而含有浅深字段时，按窗口当前实际明暗把对应旧主题归并为单一主题；读取只更新内存快照，后续修改设置时通过原 revision 保存。旧文件缺少应用配色字段时直接使用默认值，读取不会改写文件。

终端 `colorScheme` 可为 `kerminal`、`tokyoNight`、`solarized`、`github`、`catppuccin`、`dracula`、`nord`、`gruvbox` 或 `oneDark`。`fontFamily` 可为系统字体族名，也兼容旧版逗号分隔的候选字体列表；绘制时按顺序选择已安装字体，不可用时使用应用回退规则。`fontSize` 为 10–24 的整数，`lineHeight` 为 1.0–1.8 的数值，`scrollback` 为 1000–50000 行；超出范围的配置会被 validator 拒绝。

终端设置还接受以下字段，缺省时保持兼容：`bellMode` 为 `none`（默认）、`visual`、`sound` 或 `notification`；`backgroundCommandNotifySeconds` 默认 10，范围 0–3600，0 表示关闭；`osc52ClipboardWrite`、`confirmMultilinePaste`、`fontLigatures` 默认 `true`；`fontFallbacks` 默认空数组，最多 8 项，每项非空、最多 128 字符且不含控制字符；`minimumContrast` 默认 1.0，范围 1.0–21.0，必须为有限数值。

`customColorSchemes` 最多包含 32 套，每套包含非空唯一 `id`、`name`、`foreground`、`background`、`cursor` 和 16 个元素的 `ansi` 数组；所有颜色均使用 `#RRGGBB`。可选 `customColorSchemeId` 必须引用其中的 `id`；为空或省略表示不选择自定义方案，非空时在终端绘制中优先生效。关键词规则的 `triggerAction` 可为 `none`（默认）、`notify` 或 `tabBadge`。

`cursorStyle` 可为 `block`、`bar` 或 `underline`，`cursorBlink` 控制默认光标闪烁。`rightClickBehavior` 可为 `none`、`paste` 或 `menu`；`selectionCopy`、`showTabNumbers`、`confirmCloseTab` 和 `autoReconnect` 分别控制选中复制、标签序号、关闭确认和自动重连。`macOptionIsMeta` 只用于 macOS。旧 `showCommandBlockRail` 字段保留兼容，设置界面不再提供该选项。

`[terminal].agentCommandsInTerminal` 是布尔值，默认 `true`。设置界面位于「终端 → 操作与连接」。开启时，右栏助手对绑定终端使用 `terminal_write`，Shell 回显和输出显示在对应标签页。该会话通过 `ssh_command` 向绑定的 SSH 主机发送后台命令时，会收到引导它核对绑定的错误。关闭后可使用后台 SSH 或显式创建的后台终端。后续 MCP 调用读取已保存的新值。全局 MCP 和显式指向其他主机的 SSH 命令按原规则执行。

`[terminal.inlineSuggestion]` 复用既有命令提示设置。`enabled` 默认 `true`；`presentation` 可为 `off`、`inline`、`inlineAndMenu`，默认 `inlineAndMenu`。关闭总开关会同步为 `off`，选择 `off` 也会关闭总开关。`acceptKey` 为 `rightArrow`（默认）或 `disabled`；`partialAccept` 默认 `true`，控制 Alt+右方向键的分段接受。`menuShortcut` 保留 `ctrlSpace`；Ctrl+Space 和 Alt+/ 均可主动打开候选菜单。`tabOpensMenu` 默认 `false`，只有显式启用时才将 Tab 用于候选菜单。菜单 Enter 和点击只补全，不执行命令。启用设置不代表当前 Shell 已提供可信编辑状态；不支持或集成失败的会话保留普通终端输入。

`[terminal.inlineSuggestion.providers]` 的 `history`、`remotePath`、`remoteCommand`、`git`、`spec` 均默认 `true`。这些是来源开关，不保存候选或命令正文。`remoteRefresh` 为 `safe`（默认）或 `off`；`remoteProbeEnabled` 默认 `true`，与 `remoteRefresh` 的关闭状态保持一致。远端探测开关只控制远端来源，不能用来禁用本地命令历史。`auditRetentionDays` 默认 `30`，`feedbackRetentionDays` 默认 `365`，均限制在 1–3650 天；历史与接受反馈继续使用应用管理的数据库，不创建第二份历史文件。

本地会话自动加入本地目录与 PATH 命令来源，Git 来源沿用 `git` 开关；`remotePath`、`remoteCommand` 和远端探测开关只作用于 SSH 来源。依赖目录的候选使用 Shell 回报的实时目录，未知时跳过，不使用启动目录代替。PATH 来源读取应用启动时继承的环境，不承诺反映 Shell 内后续修改的 PATH、函数或别名。本地历史可跨本地会话召回；SSH 历史仅在同一已保存 host ID 内召回。

`[mcp].bindMode` 是监听范围：`loopback` 为本机，`lan` 为所有 IPv4 网卡；缺省为 `loopback`。`port` 是固定监听端口，缺省为 `37657`，有效范围 1–65535。局域网模式要求 `tokenRef = "service:kerminal:mcp-token:v1"`，对应令牌由应用保存在加密 vault；不要将令牌正文写入普通配置、日志或工作区上下文。配置校验不能创建令牌或启动服务。

`[mcp].autoStart` 是布尔值，默认 `false`。在「设置 → MCP」中启动或停止时会保存此值。为 `true` 时，Kerminal 启动后按保存的端口和范围启动 MCP。应用退出和内置 Agent 按需启动服务时保留此值。自动启动失败后可以在 MCP 设置中重试或关闭自动启动。

`autoCheckUpdates` 是顶层布尔值，默认 `true`。设置界面位于「关于 → 自动检查更新」。开启后，桌面主窗口在启动延迟 10 秒后以及运行期间每 24 小时后台静默检查一次新版本；发现可用更新时在顶部导航栏右上角显示按需更新图标（点击可直达「设置 → 关于」），未配置更新源、离线或已是最新版本时保持静默。关闭后仅在「设置 → 关于」手动点击检查更新。

`pluginCatalogUrl` 是插件市场目录的 JSON 地址。空字符串表示使用内置官方目录；自定义值必须是合法的 HTTP(S) 绝对地址，允许局域网、回环主机和非默认端口，拒绝 userinfo、fragment 与 0 端口，最长 2048 个字符。目录只读取 JSON，不要求签名文件；在应用设置界面保存后立即切换到新来源并刷新，无需重启；直接编辑 `settings.toml` 时，目录地址在下次启动生效。失败时保留原来源。不同来源的缓存相互隔离，切换来源不会复用另一来源的目录内容；正在进行的旧来源刷新不会写入新来源缓存，也不会把旧来源结果当成新来源展示。

`[workbenchLayout]` 保存稳定的工作台用户意图：`hostSidebarCollapsed` 默认 `false`，`hostSidebarWidth` 默认 `220` 且范围为 `168`–`360`；`dockPanelWidths` 默认空表，右侧 Attached 工具共用 `360` 逻辑像素内容宽度，显式宽度范围为 `130`–`1360`；`topPanelHeight` 与 `bottomPanelHeight` 默认均为 `240` 且范围为 `180`–`4000`。

以上宽高均为逻辑像素内容尺寸，不包含 `4px` 调整槽。窗口可用宽度不足时，运行时按中心区域最小宽度等布局预算临时夹紧；窄窗抽屉夹紧到实际剩余视口，这些夹紧值不写回设置。省略整个表或任一字段都使用当前默认值，不改变现有 `schema_version = 1`。

`toolRail.order` 保存 5 个工作台内置动作（`toggleHostSidebar`、`sftpWorkbench`、`commandPalette`、`settings`、`createHost`）与 8 个内置工具（`agentLauncher`、`sftp`、`snippets`、`tmux`、`ports`、`system`、`logs`、`containers`）共 13 项（以及已保留的插件工具）的全局顺序，默认依次按上述顺序排列。`toolRail.hidden` 保存隐藏项，默认空数组；允许隐藏全部工具以便右栏自动收起。`toolRail.zones` 为各工具栏图标分区归属的唯一真相源，支持 `topLeft`、`topRight`、`leftBottom`、`leftBottomRight`、`rightMain`、`rightBottom` 六个锚点区：默认 `toggleHostSidebar` 位于 `topLeft`，`sftpWorkbench`、`commandPalette` 位于 `topRight`，`settings` 位于 `leftBottom`，`createHost` 位于 `leftBottomRight`，`logs` 位于 `rightBottom`，其余工具（含插件）位于 `rightMain`。为避免收起主机栏后自锁，`toggleHostSidebar` 禁止放入 `leftBottom` 与 `leftBottomRight`，若配置为此值会在归一化时自动纠正回 `topLeft`。旧配置中的 `toolRail.bottom` 仍可只读兼容：其中尚未在 `toolRail.zones` 显式配置的工具会映射到 `rightBottom`，归一化后清空且保存时不再写出 `bottom`。`toolRail.panelPlacements` 按工具分别配置内容打开位置（仅作用于工具项），八项默认均为 `attached`：`attached` 贴靠右栏，`left` 打开在左侧栏，`top` 打开在顶部面板，`bottom` 打开在底部面板，`center` 打开为居中自由浮窗。工具栏顺序、可见性、分区归属和面板停靠位置彼此独立。

当前八个产品 ToolId 为 `agentLauncher`、`sftp`、`snippets`、`tmux`、`ports`、`system`、`logs` 和 `containers`；新配置不包含已退役的 `context` 入口。旧设置中的 `context` 值可继续读取并在保存时保留，但不会作为自定义工具栏项展示。旧 `order` 缺少当前内置项时，读取归一化会按默认顺序补齐缺项并保留用户已有顺序；`zones` 缺项按各自默认分区补齐，`panelPlacements` 缺项默认按 `attached` 处理。未知或非法 ID 是严格解码/校验错误；不得静默丢弃，原文件保留并进入既有只读恢复。配置仍通过文件或应用设置界面维护，不新增 MCP CRUD。

`dockPanelWidths` 使用相同 ToolId 映射保存各工具被拖动后的 Attached 宽度覆盖，默认空表；兼容键 `context` 仍可读取，但不参与共享宽度选择。Attached 工具共用 `360` 逻辑像素内容宽度，旧配置有多个不同宽度时优先使用当前 Attached 工具对应的旧值；该项缺失时取非 `context` 项中的最大值。用户拖动 Attached Dock 后会把同一内容宽度写入各右侧工具键，拖回默认值则清除覆盖。Center 居中宿主使用自己的布局，不套用 Attached 共享宽度；紧凑工具抽屉复用共享宽度作为首选值并受剩余视口约束。读取只建立共享运行时宽度，不自动改写旧配置。

`keybindings` 是快捷键行数组，每个 `action` 只能出现一次。`action` 使用应用已提供的动作标识；未知动作会保留在设置中但不会执行，不要用配置新增动作或 MCP 工具。`label` 和 `description` 是界面说明；`scope` 为 `global`、`terminal` 或 `workspace`；`editable` 控制设置页是否允许编辑该行。

`binding` 是通用回退键位；Windows 的 `windowsBinding` 和 macOS 的 `macBinding` 为空时回退到 `binding`。`linuxBinding` 缺省时沿用旧 Linux 行为：先使用 `windowsBinding`，该字段为空时再回退到 `binding`；写成空字符串则显式禁用 Linux 绑定。每个动作在每个平台只有一个有效绑定。

内置 `terminal.paste` 默认只作用于终端：Windows 为 `Ctrl+V`，Linux 为 `Ctrl+Shift+V`，macOS 为 `Cmd+V`。它的通用 `binding` 刻意留空；这样用户清空一个平台的覆盖值时，不会意外继承其他平台的键位。一次性旧格式迁移只会为已有的非空快捷键列表补入缺失的退出和粘贴动作；已有行及其空绑定保持不变，明确的 `keybindings = []` 也保持为空。补入粘贴动作时，若已有行占用了某个平台的默认粘贴键，只清空新粘贴行对应平台的冲突绑定。正常读取和保存不会恢复缺失动作。设置页的「恢复缺失动作」可显式补回缺少的内置行，已有自定义、空绑定和未知动作行会保留。

设置页录制时保留 Tab 和 Shift+Tab 的焦点导航。macOS 的 Cmd+C，以及各平台的 Ctrl+C、Ctrl+Shift+C 由终端复制/中断优先消费，不可绑定到 `terminal` 作用域；其它作用域中使用这些键会提示终端焦点下的优先级。Windows/Linux 的 `Ctrl+Insert`、`Shift+Insert` 和 Windows 的 `Ctrl+Shift+V` 可以绑定到 `terminal` 作用域。有匹配配置（包括多段序列）时优先执行配置动作。没有匹配配置时，`Ctrl+Insert` 复制终端选区，其余上述手势粘贴系统剪贴板。清空 `terminal.paste` 的平台键位仍保留这些标准手势。各平台按生效键位（含回退）校验。

<!-- example:settings -->
```toml
schema_version = 1
themeMode = "system"
interfaceDensity = "compact"
autoCheckUpdates = true
keybindings = [{ action = "terminal.paste", label = "粘贴到终端", description = "", binding = "", windowsBinding = "Ctrl+V", linuxBinding = "Ctrl+Shift+V", macBinding = "Cmd+V", scope = "terminal", editable = true }]
pluginCatalogUrl = ""

[appearance]
colorScheme = "kerminal"
interfaceLanguage = "system"
backgroundEnabled = false
backgroundFit = "cover"
backgroundImagePath = ""
backgroundOpacity = 100
windowOpacity = 100
windowBackdrop = "blurred"

[terminal]
fontFamily = "Cascadia Code"
fontSize = 15
lineHeight = 1.35
scrollback = 5000
cursorStyle = "block"
cursorBlink = true
colorScheme = "kerminal"
selectionCopy = false
agentCommandsInTerminal = true

[mcp]
autoStart = false
bindMode = "loopback"
port = 37657

[workbenchLayout]
hostSidebarCollapsed = false
hostSidebarWidth = 220
dockPanelWidths = {}
topPanelHeight = 240
bottomPanelHeight = 240

[toolRail]
order = ["toggleHostSidebar", "sftpWorkbench", "commandPalette", "settings", "createHost", "agentLauncher", "sftp", "snippets", "tmux", "ports", "system", "logs", "containers"]
hidden = []

[toolRail.zones]
toggleHostSidebar = "topLeft"
sftpWorkbench = "topRight"
commandPalette = "topRight"
settings = "leftBottom"
createHost = "leftBottomRight"
agentLauncher = "rightMain"
sftp = "rightMain"
snippets = "rightMain"
tmux = "rightMain"
ports = "rightMain"
system = "rightMain"
logs = "rightBottom"
containers = "rightMain"

[toolRail.panelPlacements]
agentLauncher = "attached"
sftp = "attached"
snippets = "attached"
tmux = "attached"
ports = "attached"
system = "attached"
logs = "attached"
containers = "attached"
```

## Profile

`id`、`name`、`shell`、`is_default`、`sort_order`、`created_at` 和 `updated_at` 是必需项。`shell` 是本机 shell 可执行文件，`args` 为启动参数，`cwd` 为可选工作目录，`env` 为进程环境覆盖；省略 `args` 或 `env` 时分别为空数组或空表。`is_default` 表示本地新会话的默认 Profile，`sort_order` 控制列表顺序，`created_at` / `updated_at` 是保留的时间戳字符串。Profile 本身没有分组，不接受 `sidebar_group_id`；`env` 保存在 Profile 配置文件中，不要在其中写入凭据。

全新配置根初始化时会发现当前系统可用的 Shell 并生成标准 Profile，优先把系统默认 Shell 对应项设为默认；没有可用候选时不生成。已存在或迁移的配置根即使 Profile 为空，也不会在后续启动时自动补建。

设置页管理 Profile 模板；在添加主机时选择模板，会把启动设置复制成本地主机快照。本地主机保存后出现在侧栏，并可单独修改和分组；之后编辑或删除模板不会改变已有主机。

<!-- example:profile -->
```toml
schema_version = 1
id = "work"
name = "Work shell"
shell = "<installed-shell-executable>"
args = []
cwd = "<optional-working-directory>"
env = { PROJECT_MODE = "work" }
is_default = true
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"
```

把示例中的可执行文件、目录和时间戳替换成真实值。创建、更新、删除 profile 使用配置界面；切换默认项需通过单次 profile 操作，不能分别手改多个文件的 `is_default`。

## Host 与分组

分组项包含 `id`、`name`、`sort_order` 和时间戳；host 的 `group_id` 必须指向现有分组。所有 host 必需 `id`、`name`、`protocol`、`sort_order` 和时间戳；远程主机还需 `auth_type`。远程主机的可选根字段 `note` 最多 4096 个字符，允许多行和制表符但拒绝其它控制字符；应用保存时纯空白备注会省略，有内容时保留用户输入的换行。SSH、SFTP、Telnet、RDP 还必须声明 `host`、`port`、`username`；串口主机改用唯一的 `[serial]` 表保存设备与线路参数，不重复写网络 endpoint。`tags` 只是用户标签，不决定协议，也不能保存串口参数。认证材料只能保存在加密 vault，host 文件只放 `secret_ref` / `key_passphrase_ref` 等引用。

`auth_type` 只能是 `"agent"`、`"password"`、`"key"` 或 `"none"`。SSH/SFTP 支持全部四种认证方式；RDP 只支持 `"agent"` 和 `"password"`；Telnet 与串口只支持 `"agent"`。`auth_type = "none"` 表示显式无认证登录，仅允许 SSH/SFTP，不读取本机 SSH Agent；连接时先尝试无认证登录，只有服务器声明支持密码认证时才在同一连接预算内尝试一次空密码。无认证主机不能声明 `credential_ref`、`secret_ref` 或 `key_passphrase_ref`，也不能与密码或私钥同时配置。`"agent"` 不接受凭据引用；`"password"` 只使用 `secret_ref`，不能携带 `credential_ref` 或 `key_passphrase_ref`；只有 `"key"` 使用 `credential_ref`（私钥路径）、`secret_ref` 与 `key_passphrase_ref`。省略引用表示尚未配置对应凭据，不等同于无认证。

本地主机使用 `protocol = "local"` 和 `[local]` 表，`shell`、`args` 为启动程序及参数，`cwd` 为可选工作目录。主机环境变量快照由应用写入加密 vault，`environment_ref` 仅保存绑定该主机的引用；没有环境覆盖时可省略。不要在主机文件的根表或 `[local]` 中写入 `env`、`environment` 或远程 endpoint 字段，也不要手工伪造环境引用。`migration_origin` 是应用管理的旧数据迁移去重标识，普通编辑不需要填写。

<!-- example:local-host -->
```toml
schema_version = 3
id = "local-work"
name = "Work terminal"
protocol = "local"
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"

[local]
shell = "<installed-shell-executable>"
args = []
```

SSH/SFTP 高级项使用当前 snake_case 字段：`[ssh_options.terminal]` 的 `connect_timeout_seconds` 为 1–600 秒（默认 30），`keepalive_seconds` 为 0–600 秒（默认 30，0 关闭）；`term` 是无空白/控制字符、最多 128 字节的终端类型，省略时使用 `xterm-256color`；`working_directory` 为非空且不含控制字符的默认目录。显式启动和恢复目录优先，默认目录不覆盖正在浏览或恢复的位置。`forward_agent` 为布尔值，默认 `false`；`host_key_policy` 为 `autoTrust`（默认）或 `strict`，严格策略下首次连接未知主机或指纹变更时将触发显式确认/拒绝，不静默信任。

`[ssh_options.sftp]` 的 `enabled` 默认 true，仅控制 SSH 主机附带的文件能力；`protocol = "sftp"` 始终提供文件能力，旧文件的 `enabled = false` 不会禁用该类型，下次显式保存时规范化为 true。可选 `local_start_directory` 必须是当前平台绝对路径，`remote_start_directory` 使用规范远端路径；`preserve_mtime` 默认 true，`follow_source_symlinks` 默认 false。`concurrency` 省略时继承全局每主机并发，填写时为 1–8 且仍受全局总上限约束。SSH 关闭附带 SFTP 只拒绝之后的文件/传输准入，不断开 SSH 终端或强杀在途任务。链接选项仅解引用源端，并检查范围、环路和断链；目标写入和删除不跟随链接。

RDP 选项位于 `[rdp_options]`。`client_mode` 可为 `"embedded"` 或 `"external"`；旧文件省略时按 `"external"` 读取，新建 RDP 主机表单默认为 `"embedded"`。`"embedded"` 使用 Kerminal 内置的 IronRDP 会话标签页，`"external"` 启动平台外部客户端。`fullscreen` 默认 true：内置模式表示自适应窗口，外部模式表示全屏；可选 `width`、`height` 必须成对出现，宽为 640–8192，高为 480–8192。

可用 `[[rdp_options.shared_folders]]` 配置最多 16 个本地目录。`name` 去除首尾空白后不能为空，最多 64 个字符，不能含控制字符、`/`、`\\`、`:` 或 `..`，名称不区分大小写且不能重复；`path` 必须是当前系统的 UTF-8 绝对路径，不能含控制字符；`read_only` 可省略，默认 false。内置模式通过 RDPDR 本地文件夹重定向映射这些目录；外部模式保留这些配置，但外部启动器不会映射目录。

```toml
[rdp_options]
client_mode = "embedded"
fullscreen = true

[[rdp_options.shared_folders]]
name = "Downloads"
path = 'C:\Users\demo\Downloads'
read_only = false
```

旧 camelCase 字段只在一次性迁移入口转换，不在普通读取时作为别名。

<!-- example:groups -->
```toml
schema_version = 1

[[groups]]
id = "ops"
name = "Operations"
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"
```

<!-- example:host -->
```toml
schema_version = 3
protocol = "ssh"
id = "build-host"
name = "Build host"
host = "build.example.invalid"
port = 22
username = "deploy"
auth_type = "password"
group_id = "ops"
secret_ref = "credential:kerminal:ssh:build-host:target:password:v1"
note = "由发布团队维护。\n调整前请确认维护窗口。"
tags = ["build"]
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"

[ssh_options.terminal]
connect_timeout_seconds = 30
keepalive_seconds = 30
forward_agent = false
host_key_policy = "autoTrust"
term = "xterm-256color"
working_directory = "/srv/work"

[ssh_options.sftp]
enabled = true
remote_start_directory = "/srv/work"
preserve_mtime = true
follow_source_symlinks = false
concurrency = 2
```

串口协议不写 `host`、`port`、`username`，设备路径只在 `serial.device` 保存一次；串口设置必须完整填写，`data_bits` 只能为 5–8，`stop_bits` 只能为 1 或 2，`parity` 为 `none`、`even` 或 `odd`，`flow_control` 为 `none`、`xonxoff` 或 `rtscts`。普通 `tags` 不能包含 `serial`、`serial-port`、`serial-baud`、`serial-data-bits`、`serial-stop-bits`、`serial-parity` 或 `serial-flow` 保留键。

<!-- example:serial-host -->
```toml
schema_version = 3
protocol = "serial"
id = "console"
name = "Device console"
auth_type = "agent"
note = "实验室设备控制台"
tags = ["lab"]
sort_order = 20
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"

[serial]
device = "COM7"
baud_rate = 115200
data_bits = 8
stop_bits = 1
parity = "none"
flow_control = "none"
```

Host 示例中的引用遵循 `credential:kerminal:<kind>:<host-id>:<scope>:<material>:v1` 格式：本例 `kind=ssh`、`scope=target`、`material=password`。它只是格式示意，不代表 vault 中存在该条目，也不能直接用于连接。由凭据保存流程创建与当前 host ID 匹配的实际引用。禁止写入 `password`、`credential_secret`、`inline_private_key`、`private_key` 或 `key_passphrase` 正文。

显式无认证登录示例不携带任何凭据引用：

<!-- example:no-auth-host -->
```toml
schema_version = 3
protocol = "sftp"
id = "anonymous-sftp"
name = "Anonymous SFTP"
host = "files.example.invalid"
port = 22
username = "anonymous"
auth_type = "none"
sort_order = 30
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"
```

## Snippet

`id` 必须与文件名一致；`title` 是列表名称，`command` 是待插入或执行的命令，`scope` 限定为 `any`、`local` 或 `ssh`。`tags` / `category` 用于组织，`risk` 描述操作风险，`default_action` 选择插入或运行，`sort_order` 控制顺序。`variables` 和 `context_bindings` 可选；每个变量都必须显式提供 `name`、`label`、`kind` 和 `render_strategy`，模板占位符必须声明变量。敏感变量不得保存默认值或建议值，秘密值在运行时输入，不写入模板文件。

<!-- example:snippet -->
```toml
schema_version = 1
id = "inspect-host"
title = "Inspect host"
command = "hostname && uptime"
description = "Read basic host status"
tags = ["inspect"]
scope = "ssh"
category = "diagnostics"
risk = "inspect"
default_action = "insert"
variables = []
context_bindings = []
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"
```

## Workflow

`title`、`scope`、`sort_order` 和时间戳描述整个流程；`[[steps]]` 按 `sort_order` 递增执行。每步有唯一 `id`、`title` 和 `command`；`scope` 可按步骤进一步收窄，`requires_confirmation` 是 UI 风险提示，不代表 MCP 审批。

<!-- example:workflow -->
```toml
schema_version = 1
id = "inspect-release"
title = "Inspect release host"
description = "Run read-only checks in order"
tags = ["inspect"]
scope = "ssh"
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"

[[steps]]
id = "hostname"
title = "Show hostname"
command = "hostname"
scope = "ssh"
requires_confirmation = false
sort_order = 10
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"

[[steps]]
id = "uptime"
title = "Show uptime"
command = "uptime"
scope = "ssh"
requires_confirmation = false
sort_order = 20
created_at = "<preserve-existing-timestamp>"
updated_at = "<preserve-existing-timestamp>"
```

## 修改与保密规则

- 只改请求涉及的文件和字段；保留现有 schema、注释、未知字段、时间戳和排序。应用写入按原始文件 revision 做并发检查。
- 文件 ID 使用 ASCII 字母、数字、点、下划线或连字符；不能是 `.` 或 `..`。普通 host ID 不能是保留名 `groups`，路径文件名 stem 必须与文档 `id` 一致。
- `hosts/groups.toml` 的 `groups[].id` 必须唯一。本地和远程 Host 的 `group_id` 若设置，必须引用现存分组；Profile 不保存分组。`__ungrouped__` 是运行时标识，不写入文件。
- 不要手工编辑 `secrets/` 或 `sync/`。`vault-key.toml`、`sync-secrets.enc`、密钥备份、`.storage-transactions/`、vault 事务 journal、`sync/`、SQLite、运行日志、Agent 运行态文件和 `.storage.lock` 属于本机状态；跨设备同步由应用内置端到端加密引擎自动打包处理。
- 未经请求不要直接编辑 `workspace/session.json`、`data/command.sqlite`、`sync/` 或 `secrets/`。

## 校验

修改完成后调用 `kerminal_config_validate`，选择 `all`、`settings`、`profiles`、`hosts`、`snippets` 或 `workflows`；跨文件修改使用 `all`。省略 scope 也表示 `all`。validator 是只读操作：`valid = false` 表示报告中有诊断，但仍是一次成功的校验响应；按相对路径、行列和键修复后重新运行。它不会修复、格式化、覆盖文件或执行配置 CRUD。若 MCP 未运行，手动核对同一规则并明确说明未运行 validator。

配置文件直接由用户、应用配置界面或获准的工作区文件编辑完成；MCP 不提供 settings/profile/host/snippet/workflow CRUD 工具。MCP 仅承载必须依赖运行态应用、终端、已保存连接或诊断上下文的能力。
