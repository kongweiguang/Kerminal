//! 通过 Kerminal Host API 筛选 SSH 主机并安全部署公钥的纯逻辑模块。
//!
//! 公钥先校验为单行 OpenSSH 格式，再经纯 ASCII Base64 编码后嵌入 POSIX sh 幂等脚本，
//! 彻底消除 shell 元字符与换行注入风险。
//!
//! @author kongweiguang

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde_json::{Value, json};
use ssh_key::PublicKey;

/// 从 `hosts.list` Host API 回执中筛选 SSH 主机，投影为原生视图 `select_options` 所需的 `{label, value}` 列表。
///
/// @author kongweiguang
pub fn ssh_host_options_from_response(response: &Value) -> Vec<Value> {
    let Some(hosts) = response.get("hosts").and_then(Value::as_array) else {
        return Vec::new();
    };
    hosts
        .iter()
        .filter_map(|host| {
            let kind = host.get("kind").and_then(Value::as_str)?;
            if !kind.eq_ignore_ascii_case("ssh") {
                return None;
            }
            let id = host.get("id").and_then(Value::as_str)?.trim();
            let name = host
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(id);
            if id.is_empty() {
                return None;
            }
            Some(json!({
                "label": name,
                "value": id,
            }))
        })
        .collect()
}

/// 为指定 OpenSSH 单行公钥构造无注入、幂等的远端 `authorized_keys` 追加脚本。
///
/// 脚本执行步骤：
/// 1. 设 `umask 077`，确保 `~/.ssh` 目录权限为 `700`、`authorized_keys` 权限为 `600`；
/// 2. 通过 Base64 解码还原单行公钥；
/// 3. 用 `grep -Fxq` 精确检查是否已存在：若已存在输出 `ALREADY_EXISTS`，否则追加并输出 `ADDED`。
///
/// @author kongweiguang
pub fn build_authorized_keys_script(public_key_openssh: &str) -> Result<String, String> {
    let trimmed = public_key_openssh.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("公钥格式无效，无法部署".into());
    }
    // 严格复用 ssh-key 解析器二次验证，拒绝任意拼接文本进入远端脚本。
    let parsed = PublicKey::from_openssh(trimmed)
        .map_err(|_| "公钥未通过 OpenSSH 格式校验，已中止部署".to_owned())?;
    let normalized = parsed
        .to_openssh()
        .map_err(|_| "重新编码标准 OpenSSH 公钥失败".to_owned())?;
    if normalized.chars().any(char::is_control) {
        return Err("规范化后的公钥包含控制字符，已中止部署".into());
    }
    let encoded = BASE64_STANDARD.encode(normalized.as_bytes());
    Ok(format!(
        "umask 077 && mkdir -p ~/.ssh && chmod 700 ~/.ssh && \
         key=$(printf '%s' '{encoded}' | (base64 -d 2>/dev/null || base64 -D 2>/dev/null)) && \
         test -n \"$key\" && \
         touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && \
         if grep -Fxq \"$key\" ~/.ssh/authorized_keys; then \
           printf 'KERMINAL_KEY_ALREADY_EXISTS\\n'; \
         else \
           if [ -s ~/.ssh/authorized_keys ] && [ \"$(tail -c 1 ~/.ssh/authorized_keys | wc -l)\" -eq 0 ]; then \
             printf '\\n' >> ~/.ssh/authorized_keys; \
           fi && \
           printf '%s\\n' \"$key\" >> ~/.ssh/authorized_keys && printf 'KERMINAL_KEY_ADDED\\n'; \
         fi"
    ))
}

/// 解释远端 `ssh.exec` 回执，明确区分新增成功、已存在和执行失败。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeployOutcome {
    Added,
    AlreadyExists,
}

/// 根据 `ssh.exec` 返回的退出码与标准输出判定部署结果；非 0 退出码或未知输出一律按失败处理。
///
/// @author kongweiguang
pub fn interpret_deploy_response(response: &Value) -> Result<DeployOutcome, String> {
    let success = response
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stdout = response
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let stderr = response
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if !success {
        let code = response
            .get("exitCode")
            .and_then(Value::as_i64)
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".into());
        let detail = if stderr.is_empty() {
            format!("远端命令执行失败（exitCode={code}）")
        } else {
            format!("远端命令执行失败（exitCode={code}）：{stderr}")
        };
        return Err(detail);
    }
    if stdout.contains("KERMINAL_KEY_ALREADY_EXISTS") {
        Ok(DeployOutcome::AlreadyExists)
    } else if stdout.contains("KERMINAL_KEY_ADDED") {
        Ok(DeployOutcome::Added)
    } else {
        Err("远端未返回确认标记，无法确认公钥是否已写入 authorized_keys".into())
    }
}
