<!-- @author kongweiguang -->

# SSH 密钥生成器插件（`kongweiguang.ssh-keygen`）

面向 Kerminal 的独立外部插件，提供纯 GPUI 原生界面与 Rust Sidecar，用于本地生成、查看、派生、改密、安全保存并部署 OpenSSH 公私钥对。

## 核心能力

- **生成密钥**：支持 `Ed25519`（默认）、`ECDSA (P-256 / P-384)`、`RSA (2048 / 4096)`，支持自定义注释与可选 OpenSSH 口令加密；展示 SHA-256 指纹与标准单行 OpenSSH 公钥。
- **安全保存与复制**：一键复制公钥和指纹；默认预填 `~/.ssh` 与对应算法文件名；防误覆盖、拒符号链接、原子写入，并在 Unix 下收紧为 `0600`、在 Windows 下收紧为当前用户独占 DACL。
- **一键部署到已保存 SSH 主机**：复用 Kerminal 受控 `hosts.list` 与 `ssh.exec` Host API，经 Base64 编码幂等写入远端 `~/.ssh/authorized_keys`（无命令注入）。
- **查看 / 派生 / 改密**：加载已有本地 OpenSSH 私钥（支持口令解密），查看指纹、复制或导出 `.pub` 公钥，以及修改/移除口令与注释后另存。

## 构建、验收与本地安装

在 Kerminal 仓库根目录执行：

```powershell
# 1. 运行插件单元与 JSON-RPC 端到端测试
cargo test --manifest-path plugins/ssh-keygen/Cargo.toml

# 2. 构建纯 Rust kerminal-plugin CLI（若尚未构建）
cargo build --locked -p kerminal-plugin-cli

# 3. 切入插件目录执行构建、校验、协议一致性验收与打包（Windows x86_64 示例）
Push-Location plugins/ssh-keygen
..\..\target\debug\kerminal-plugin.exe build --platform windows-x86_64
..\..\target\debug\kerminal-plugin.exe check
..\..\target\debug\kerminal-plugin.exe conformance .kerminal\build\bin\sidecar.exe --id kongweiguang.ssh-keygen --version 1.0.0
..\..\target\debug\kerminal-plugin.exe package --platform windows-x86_64
Pop-Location
```

打包产物位于 `plugins/ssh-keygen/.kerminal/packages/kongweiguang.ssh-keygen-1.0.0-windows-x86_64.kplugin`，可在 Kerminal 「设置 → 扩展 → 从文件安装…」中安装并重启生效，或使用 `kerminal-plugin dev` 在隔离配置根中实时预览。
