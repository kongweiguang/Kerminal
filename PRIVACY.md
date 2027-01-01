<!-- @author kongweiguang -->

# Privacy Policy

**Last updated:** 2027-01-01

This privacy policy explains how **Kerminal** handles data across the desktop application (`kerminal`), the bundled headless MCP server (`kerminal-mcp`), and the plugin CLI (`kerminal-plugin`) on Windows, macOS, and Linux.

Kerminal is a **local-first** desktop terminal and remote workbench. It does **not** require a Kerminal account, operates **no** Kerminal-hosted cloud backend for user data, and collects **no** telemetry, usage analytics, advertising identifiers, or automatic crash reports.

## 1. Data Stored Locally

By default, Kerminal stores all application data locally inside your data root directory:

- **Stable releases:** `~/.kerminal`
- **Development / beta builds:** `~/.kerminal-gpui`
- **Custom override:** the directory specified by `KERMINAL_CONFIG_ROOT`

Local data categories include:

| Data Category | Local Location | Details |
| --- | --- | --- |
| **Configuration & connection metadata** | `settings.toml`, `profiles/`, `hosts/`, `snippets/`, `workflows/`, `workspace/session.json` | Preferences, themes, keybindings, toolbar layout, shell profiles, saved hostnames/ports/usernames/protocol options/notes/tags, snippets, workflows, and workspace tab/pane layout. Host and profile TOML files store secret references (`secret_ref`, `key_passphrase_ref`, `environment_ref`) rather than plaintext credentials. |
| **Encrypted credential vault** | `secrets/vault.toml`, `secrets/vault-key.toml` | Passwords, SSH private keys and passphrases, local host environment snapshots, the optional MCP LAN bearer token, and plugin secrets are encrypted locally with `XChaCha20-Poly1305`. `secrets/vault-key.toml` is stored with current-user-only filesystem permissions (Windows SID DACL / Unix `0600`) and is never written to logs or synced in plaintext. |
| **Sync credentials** | OS keychain (`io.github.kongweiguang.kerminal.sync`) or fallback `secrets/sync-secrets.enc` | Stores your sync passphrase and sync backend credentials when encrypted sync is enabled. If the OS keychain is unavailable, Kerminal falls back to `secrets/sync-secrets.enc`, encrypted with `XChaCha20-Poly1305` and protected with current-user-only permissions. |
| **SSH host keys** | `known_hosts` | Trusted remote SSH server host key fingerprints according to your configured `host_key_policy`. |
| **Command history & suggestions** | `data/command.sqlite` | Local SQLite database storing `command_history`, `command_suggestion_feedback`, `snippet_preferences`, and `snippet_usage_receipts` to power local/per-host command suggestions. Configurable retention defaults to `auditRetentionDays = 30` and `feedbackRetentionDays = 365`. |
| **Operational & extension state** | `data/port-forwards/definitions.json`, `data/transfer-recovery.json`, `agents/sessions/`, `plugins/` | Port-forward definitions, file-transfer recovery metadata, local AI agent workspace metadata and resume checkpoints, installed plugins, and cached plugin catalogs. |
| **Application logs & session recordings** | `logs/kerminal.*.log`, `logs/sessions/` | Application logs rotate daily (up to 8 files retained) and apply allowlist redaction (`<redacted>`) so credentials, file paths, and terminal output are excluded. Asciicast session recordings are created only when explicitly started by the user and apply terminal secret redaction before writing. |
| **Local recovery backups** | `.kerminal-recovery/` | Created only when you invoke backup-and-initialize recovery or when Kerminal quarantines incompatible plugin residues. Recovery backups remain strictly local and are never uploaded. |

## 2. Network Transmissions & Third-Party Services

Kerminal **never** collects or sends telemetry, analytics, or crash dumps. Network requests occur only for the features described below:

### User-Initiated Remote Connections
- SSH, SFTP, embedded or external RDP (including CredSSP/KDC authentication requests when required by the target environment), Telnet, serial, container, and file-transfer traffic is transmitted directly between your device and the endpoints you configure.
- When enabled for RDP sessions, clipboard contents (text, images, or files) and explicitly configured local shared folders are exchanged directly with the remote RDP host.

### Optional End-to-End Encrypted Configuration Sync
- **Disabled by default.** Sync runs only after you explicitly configure and enable it.
- Encrypted configuration snapshots are transmitted solely to the storage backend you choose: a user-configured **WebDAV** server, **S3-compatible** object storage, a **local or cloud-synced folder**, or (in Kerminal `0.4.x` releases) a user-configured **Git repository**. Kerminal operates no sync server of its own.
- Synced configuration and credential vault entries are encrypted **client-side** before leaving your device (`XChaCha20-Poly1305`, with `Argon2id` + `HKDF-SHA256` key-envelope wrapping in current versions).
- `secrets/vault-key.toml` is never uploaded in plaintext; only a key envelope protected by your sync passphrase or recovery code is stored remotely when sync is enabled.
- Local runtime files—including application logs, `data/command.sqlite`, agent runtime files, local sync credentials and state, and `.storage.lock`—are **never** synced.
- Any data stored on your chosen remote backend is governed by that backend provider's terms and privacy policy.

### Update Checks (Optional, Configurable)
- Controlled by `autoCheckUpdates` under **Settings → About** (enabled by default in signed release builds).
- When enabled, Kerminal requests the static release manifest from `https://github.com/kongweiguang/Kerminal/releases/latest/download/kerminal-updater.json` 10 seconds after startup and every 24 hours thereafter (or when you click check manually).
- Update checks send no personal data or telemetry. Standard HTTPS request metadata (such as your IP address) is handled by GitHub in accordance with GitHub's Privacy Statement.

### Plugin Marketplace & Third-Party Plugins (On-Demand)
- When browsing or installing extensions, Kerminal fetches the catalog JSON from `https://github.com/kongweiguang/Kerminal-Plugins/releases/download/catalog-v1/catalog.json` by default, or from a custom `pluginCatalogUrl` you configure.
- Installed plugins run as isolated subprocesses with your user privileges and may perform their own network requests or handle data independently. Install and enable only plugins you trust.

### Local MCP Server & AI Agent Launchers (Optional)
- `kerminal-mcp` (stdio) and the optional desktop Streamable HTTP MCP server (disabled by default; binds to `127.0.0.1:37657` unless you explicitly switch to LAN mode with encrypted vault bearer-token authentication) serve only local or authorized MCP clients.
- Built-in AI Agent launchers start user-installed third-party CLIs (such as Codex, Claude Code, PI Agent, or custom CLIs) locally. Any outbound data sent by those CLIs or external MCP hosts is governed by their respective providers' privacy policies.

## 3. Retention, Deletion, and User Controls

You retain full control over your data:

- **Disable automatic update checks:** Toggle off **Auto-check updates** in **Settings → About** (or set `autoCheckUpdates = false` in `settings.toml`).
- **Disable sync & clear sync credentials:** Disable sync in **Settings → Sync** and choose to clear stored local sync credentials (removes both the OS keychain entry and `secrets/sync-secrets.enc`). Delete remote encrypted objects directly from your chosen WebDAV, S3, folder, or Git backend if desired.
- **Control command history & suggestions:** Adjust `auditRetentionDays` and `feedbackRetentionDays` (1–3650 days), toggle individual suggestion providers, or disable inline suggestions in `settings.toml` / Settings.
- **Stop or disable MCP HTTP:** Stop the server and disable auto-start in **Settings → MCP**.
- **Uninstall plugins:** Remove extensions in **Settings → Extensions**.
- **Delete all local data:**
  1. Quit Kerminal completely (including its tray process).
  2. Disable sync and clear credentials (or manually remove the `io.github.kongweiguang.kerminal.sync` entry from your OS credential store).
  3. Delete your Kerminal data directory (`~/.kerminal`, `~/.kerminal-gpui`, or your custom `KERMINAL_CONFIG_ROOT`) and uninstall/remove the application binaries.

## 4. Changes to This Policy

Updates to this privacy policy will be published in [`PRIVACY.md`](PRIVACY.md) in the official Kerminal repository with an updated **Last updated** date.

## 5. Contact

If you have questions about this privacy policy or Kerminal's data handling, please open an issue at:

- https://github.com/kongweiguang/Kerminal/issues
