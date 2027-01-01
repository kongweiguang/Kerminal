<!-- @author kongweiguang -->

<div align="center">
  <img src="resources/icons/128x128.png" width="72" height="72" alt="Kerminal icon" />
  <h1>Kerminal</h1>
  <p><strong>Native Rust + GPUI desktop terminal & remote workbench — multi-protocol sessions, AI Agents & MCP, and zero-WebView native plugins in one app.</strong></p>
  <p>
    <a href="https://github.com/kongweiguang/Kerminal/releases/latest">Download</a> ·
    <a href="#quick-start">Quick start</a> ·
    <a href="#ai-agents-and-dual-mode-mcp">AI &amp; MCP</a> ·
    <a href="#pure-native-plugin-system">Plugins</a> ·
    <a href="#architecture">Architecture</a> ·
    <a href="README.zh-CN.md">简体中文</a>
  </p>
</div>

![Kerminal dark workbench showing translucent glass backdrop, colored tab groups, unified protocol host icons, full-width terminal, and right tool rail](docs/assets/readme/workbench.png)

Kerminal is a native desktop terminal workbench built with Rust, GPUI, and GPUI Kit. Run local shells, SSH, SFTP, embedded RDP, Telnet, and serial sessions across colored tab groups, nested splits, and multiple windows; open file transfers, container management, server monitoring, tmux, and AI agents from a customizable toolbar; connect external AI clients over headless stdio or desktop HTTP MCP; and extend hosts, native UI views, and MCP tools through a pure-GPUI plugin system.

<sub>Captured from the native Windows app with demo data.</sub>

## Download and install

Download the package for your platform from [GitHub Releases](https://github.com/kongweiguang/Kerminal/releases/latest):

| Platform | Package |
| --- | --- |
| Windows x64 | `.exe` installer for the current user |
| Linux x64 | `.AppImage` or `.deb` |
| macOS | Apple Silicon or Intel `.dmg` |

The Windows installer is unsigned and the macOS packages are unnotarized. Verify downloads against `SHA256SUMS.json` on the release page if your OS displays a warning. Linux requires system graphics libraries, and the `.deb` package requires glibc 2.35 or later. Installation and desktop interaction on macOS still await verification on physical macOS hardware.

**macOS shows "is damaged and can't be opened".** Because the bundle is unsigned and unnotarized, drag `Kerminal.app` into `/Applications` and remove the quarantine attribute in Terminal:

```bash
xattr -dr com.apple.quarantine /Applications/Kerminal.app
```

Prefix with `sudo` if needed. On Apple Silicon, if it still fails to launch due to a missing signature, run `codesign --force --deep --sign - /Applications/Kerminal.app`.

**Data root, upgrades & updates.** Quit the old app completely (including its tray process) and back up your data directory before upgrading. Release builds use `~/.kerminal` and ship **3 executables** (`kerminal`, `kerminal-mcp`, and `kerminal-plugin`); development and beta builds default to `~/.kerminal-gpui`. On startup, a pure current-format root guard initializes empty roots automatically (`data_format = 4, migration_contract = 5`) and validates existing roots without running legacy 0.3.x in-place format converters. If a root contains legacy, unsupported, future, or corrupted markers (or unknown non-empty files), Kerminal never overwrites your data and opens a protected native recovery window offering **backup to `.kerminal-recovery/` and initialize fresh** or **open an isolated workspace**. Recoverable plugin residues are quarantined safely under `.kerminal-recovery/`. Silent background update checks surface a titlebar indicator when a newer release is ready.

## Quick start

1. **Open a terminal or connect to a host.** Click `+` in the title bar to open a local shell, or click `+` at the bottom of the left sidebar to add SSH, SFTP, embedded RDP, Telnet, serial, or local hosts — or import directly from `~/.ssh/config`.
2. **Split and organize.** Split panes right or down from the pane header (right-click a split button to pick another host for the new pane). Organize tabs into colored tab groups, zoom any pane temporarily, or detach tabs into independent windows without disconnecting.
3. **Open session tools.** Open files, containers, server monitoring, tmux, port forwarding, snippets, or command history from the right tool rail, or launch the dual-pane SFTP workspace from the top toolbar.
4. **Use AI and extensions.** Launch Codex, Claude Code, or PI Agent beside your terminal from the Agent panel, copy headless `kerminal-mcp` configs under **Settings → MCP**, or browse and install native plugins under **Settings → Extensions**.

## What you can do

### Terminals & multi-protocol connections

- **Unified multi-protocol workbench.** Manage local shells (profile templates), SSH, standalone SFTP, Telnet, serial devices (with a dedicated serial toolbar), and **embedded native RDP**. SSH supports passwords, private keys, SSH agents, explicit no-auth login, proxies, multi-hop jump hosts, auxiliary connection pooling, configurable `known_hosts` policies, and an `~/.ssh/config` import wizard.
- **Embedded native RDP.** Powered by IronRDP with MS-RDPEGFX and hardware H.264, bidirectional clipboard and file streaming (CLIPRDR), local shared folder redirection (RDPDR), canvas file drag-and-drop, exclusive fullscreen with an auto-hiding HUD, standalone window detach/re-attach, or optional external client mode per host.
- **Power-user terminal features.** Colored tab groups (preset + HSV custom colors), nested splits and Pane Zoom, multi-window zero-disconnect tab detach/merge, Vi Copy Mode, Quick Select (highlight and copy visible paths, URLs, and tokens), shell prompt jumping and copy-last-output, safe multiline paste preview, asciicast session recording, cursor-anchored command suggestions, keyword highlighting with one-click built-in presets, synchronized broadcast input to selected panes, auto-reconnect, Quick Open, and Command Palette.

### File transfers, built-in editor & remote ops

- **SFTP workspace & ZMODEM.** Browse current-session files in the sidebar or transfer between endpoints in the dual-pane SFTP workspace with cancel, retry, conflict handling, and transfer recovery records. With `lrzsz` installed remotely, SSH panes natively support `rz` uploads and `sz` downloads (press `Enter` to open the system file picker or `Esc` to cancel; duplicate downloads keep both files).
- **Built-in native editor.** Open and edit local, SFTP, and container text/code files directly inside workspace tabs.
- **Remote operations.** Monitor server resources and processes over SSH; manage Docker, Podman, and Compose (logs, YAML, exec shells, container files); manage tmux sessions and SSH port forwarding (including proxy scripts). Available actions depend on the connection type, remote tooling, and account permissions.

### Customizable workspace & file-first configuration

- **Frameless Settings workspace tab.** Settings opens as a full-height singleton workspace tab so you can switch freely with terminal tabs, preview shell changes live, and rely on automatic saving.
- **Six-zone customizable toolbar.** Drag and reorder actions and tool buttons directly across six anchor zones (titlebar left/right, sidebar bottom-left/bottom-right, right rail upper/lower), toggle visibility, and choose each tool's panel placement (attached right, left, top, bottom, or floating window). Empty zones collapse automatically to reclaim canvas space.
- **Themes, TOML config & encrypted sync.** Light, dark, or system mode × 6 app palettes (Kerminal, JetBrains, Fleet, Xcode, Claude, VS Code), independent terminal color schemes with zero-dependency `.itermcolors` / `.toml` import, 3 UI density presets, window opacity, frosted blur backdrop and wallpaper materials, per-platform shortcuts, human-editable TOML configs, an `XChaCha20-Poly1305` encrypted credential vault, and end-to-end encrypted Git config sync with write-permission probing. See the [configuration guide](crates/kerminal-storage/resources/config-guide.md).

<details>
<summary>See light appearance settings and six-zone toolbar customization</summary>

![Kerminal light-mode frameless Settings tab showing categorized navigation, six app palettes, and interface density controls](docs/assets/readme/appearance.png)

![Kerminal Toolbar settings page managing six anchor zones, visibility toggles, and tool panel placement](docs/assets/readme/toolbar.png)

</details>

## AI agents and dual-mode MCP

![Kerminal built-in AI Agent panel docked beside the terminal, supporting Codex, Claude Code, PI Agent, and custom CLIs](docs/assets/readme/agent.png)

### Built-in AI Agent panel

- Launch **Codex**, **Claude Code**, **PI Agent**, or any custom CLI launcher right beside your active terminal.
- Explicitly resume, rename, archive, or delete past agent sessions; regular tab switching preserves the agent's bound target without drifting.
- Terminal settings let you route agent commands visibly into the bound terminal or to background terminals; built-in Codex and Claude Code launch with full access by default.

### Dual-mode MCP server for external AI clients

- **Headless stdio (`kerminal-mcp`).** Bundled with the installer and launched directly by external MCP clients (Claude Code, Codex, PI Agent, etc.) **without opening the Kerminal desktop window**; copy ready-to-paste client configs from **Settings → MCP**.
- **Desktop Streamable HTTP.** Start or stop the local HTTP endpoint from **Settings → MCP** (default `http://127.0.0.1:37657/mcp`, remembering your auto-start preference); optional LAN mode enforces encrypted vault bearer-token auth (for trusted networks only).
- **Full runtime tool catalog.** Call `kerminal_help` and `kerminal_runtime_snapshot` to discover available tools covering background/interactive PTYs, SSH execution, SFTP file transfer, Docker / Podman / Compose, tmux, port forwarding, server monitoring, command history, config validation & diagnostics, and **bridged plugin MCP tools (`plugin_<publisher>_<name>_<tool>`)**. Permissions and approvals are managed by the MCP host. See [MCP tool definitions](crates/kerminal-mcp/resources/tool_catalog.json).

## Pure-native plugin system

![Kerminal Extensions marketplace rendered with pure GPUI native views, showing catalog entries, details, and one-click install](docs/assets/readme/extensions.png)

Kerminal ships a **zero-WebView, pure-GPUI native plugin system** whose extensions automatically inherit your theme, palette, density, and keyboard interactions:

- **Native GPUI views.** Plugin UIs are declared as typed native view nodes (sections, lists, key-value rows, copy lists, forms, selects, QR codes, tabs, notices) and rendered directly by GPUI — no embedded browser engine.
- **Isolated runtimes.** Supports declarative (`None`), long-running bidirectional JSON-RPC (`Sidecar`), and spawn-on-demand with immediate process-tree reaping (`Oneshot`) managed by `ProcessSupervisor`.
- **Extension points:**
  - **Custom host & connection types** (`host.test` / `host.open`), returning either a native plugin workspace tab or a controlled local terminal intent;
  - **UI surfaces** across the tool rail/sidebar, workspace tabs, settings pages, commands, and shortcuts;
  - **AI / MCP tool bridge** via `contributes.mcp_tools`, automatically exposing schema-validated `plugin_<publisher>_<name>_<tool>` entries over both desktop HTTP and headless stdio MCP;
  - **Host APIs** including `workspace.context`, plugin-owned `terminal.*`, `ssh.exec`, `sftp.*`, `port_forward.*`, `state.*`, and validated `shell.openExternal`.
- **Built-in marketplace & pure Rust SDK.** Search, install, update, uninstall, or drop in local packages under **Settings → Extensions** from the official or custom JSON catalog (installation and enablement changes take effect after restart; Sidecar and Oneshot plugins run with your user privileges, so enable only trusted plugins). Build cross-platform plugins with zero JS runtime using the pure-Rust `kerminal-plugin` CLI (`create` / `build` / `check` / `package`). See the [plugin catalog](https://github.com/kongweiguang/Kerminal-Plugins) and [developer examples](sdk/examples/README.md).

## Architecture

![Kerminal system architecture overview showing the 14-crate vertical-subsystem modular monolith, dual composition roots, isolated plugin runtimes, and local data-root boundary](docs/assets/readme/architecture.svg)

Kerminal is structured as a vertical-subsystem Rust modular monolith (14 `kerminal-*` product crates + `xtask` + 3 plugin SDK crates) distributing three binaries (`kerminal`, `kerminal-mcp`, and `kerminal-plugin`): `kerminal-desktop` (desktop GUI) and `kerminal-mcp-bin` (standalone headless stdio, zero GPUI/UI/RDP/Agent/Platform dependencies) serve as thin composition roots owning single-instance coordination, pure current-format root guarding (`.kerminal-recovery/` backup-and-init / isolated workspace), and shared runtime wiring; `kerminal-ui` and `kerminal-mcp` (desktop Streamable HTTP `:37657` and standalone headless stdio) stay pure shells orchestrating use cases through `kerminal-core` with zero direct backend or I/O dependencies. Backend capabilities are isolated by vertical domain into `kerminal-storage`, `kerminal-session`, `kerminal-files`, `kerminal-ops`, `kerminal-plugin-host`, `kerminal-platform`, `kerminal-rdp`, and `kerminal-agent`. On the hot path, `kerminal-session` publishes immutable terminal frames through a lock-free `ArcSwapOption<PublishedFrame>` slot with 8ms burst pacing; `kerminal-ui` isolates per-pane rendering, cursor blink, and visual bell inside `TerminalPaneView` backed by a zero-alloc `RowLayoutCache`, virtualizes large host trees and file browsers (O(visible) cached projections), and reads pre-sorted `Arc<HostCatalogSnapshot>` catalogs directly from `kerminal-storage`'s `ConfigurationIndex` without per-call cloning. `kerminal-terminal` is a zero-workspace-dependency, zero-I/O terminal engine maintaining separate snapshots for desktop rendering and MCP consumers. External plugins run as isolated Sidecar / Oneshot subprocesses under `kerminal-plugin-host`'s `ProcessSupervisor` over bidirectional JSON-RPC (`plugins/state.toml` pure schema 3), while local TOML configs, a lean 4-table SQLite WAL v4 database in `kerminal-ops` (`command_history`, `command_suggestion_feedback`, `snippet_preferences`, `snippet_usage_receipts`) driving feedback-ranked command suggestions, and the `XChaCha20-Poly1305` encrypted vault coordinate access under a root `.storage.lock`.

## Run from source

Install the pinned Rust toolchain and your platform's build dependencies — see [Rust toolchain](rust-toolchain.toml) and [build dependencies](.github/workflows/gpui-release.yml):

```bash
git clone https://github.com/kongweiguang/Kerminal.git
cd Kerminal
cargo xtask run
```

Stable releases default to `~/.kerminal`, while source builds default to `~/.kerminal-gpui`. Set `KERMINAL_CONFIG_ROOT` to use an isolated directory. Run `cargo xtask smoke` for an isolated native startup check, or `cargo xtask ci` for the full architecture, formatting, check, Clippy, and test gate.

## License

Kerminal is licensed under **GPL-3.0-or-later**. [License](LICENSE) · [Third-party notices](THIRD_PARTY_NOTICES.md) · [Privacy policy](PRIVACY.md)
